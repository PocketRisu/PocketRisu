//! RisuSave container formats (utils.cjs): magic-header decode across raw /
//! compressed / stream / risusave block layouts, legacy msgpack encode, and
//! the shared preset template.

use crate::msgpack;
use crate::state::{now_ms, SharedDb};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::io::Write;

pub const MAGIC_HEADER: [u8; 11] = [0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7];
pub const MAGIC_COMPRESSED_HEADER: [u8; 11] = [0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 8];
pub const MAGIC_STREAM_COMPRESSED_HEADER: [u8; 11] = [0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 9];
pub const MAGIC_RISUSAVE_HEADER: [u8; 9] = *b"RISUSAVE\0";

/// utils.cjs: every decompression path is bounded to 256 MiB — `gunzipStream`
/// and `boundedDecompress` pass `maxOutputLength: 256 * 1024 * 1024`, and the
/// RISUSAVE block loop additionally caps the TOTAL expanded output of all
/// blocks in one file at the same ceiling (a gzip bomb of many small blocks
/// must fail, not exhaust memory).
pub const MAX_EXPANDED_BYTES: usize = 256 * 1024 * 1024;
/// The marker utils.cjs keeps on the error (`error.code ===
/// 'ERR_BUFFER_TOO_LARGE'`) so callers skip their lenient fallbacks.
pub const ERR_BUFFER_TOO_LARGE: &str = "ERR_BUFFER_TOO_LARGE";

fn too_large() -> String {
    format!("{ERR_BUFFER_TOO_LARGE}: Decoded database exceeds size limit")
}

fn is_too_large(error: &str) -> bool {
    error.starts_with(ERR_BUFFER_TOO_LARGE)
}

const RISU_SAVE_TYPE_ROOT: u8 = 1;
const RISU_SAVE_TYPE_CHARACTER_WITH_CHAT: u8 = 2;
const RISU_SAVE_TYPE_CHAT: u8 = 3;
const RISU_SAVE_TYPE_BOTPRESET: u8 = 4;
const RISU_SAVE_TYPE_MODULES: u8 = 5;
const RISU_SAVE_TYPE_REMOTE: u8 = 6;
const RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT: u8 = 7;
const RISU_SAVE_TYPE_ROOT_COMPONENT: u8 = 8;
const RISU_SAVE_TYPE_PLUGINS: u8 = 9;
const RISU_SAVE_TYPE_LOADOUTS: u8 = 10;
const RISU_SAVE_TYPE_PLUGIN_STORAGE: u8 = 11;

pub fn check_header(data: &[u8]) -> &'static str {
    if data.len() < MAGIC_HEADER.len() {
        return "short";
    }
    if data[..11] == MAGIC_HEADER[..] {
        return "raw";
    }
    if data[..11] == MAGIC_COMPRESSED_HEADER[..] {
        return "compressed";
    }
    if data[..11] == MAGIC_STREAM_COMPRESSED_HEADER[..] {
        return "stream";
    }
    if data[..9] == MAGIC_RISUSAVE_HEADER[..] {
        return "risusave";
    }
    "none"
}

fn gunzip_auto(data: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    // fflate's decompressSync accepts gzip, zlib and deflate-raw.
    for make in [
        Gunzip::Gz,
        Gunzip::Zlib,
        Gunzip::Raw,
    ] {
        let mut out = Vec::new();
        let reader: Box<dyn Read> = match make {
            Gunzip::Gz => Box::new(flate2::read::MultiGzDecoder::new(data)),
            Gunzip::Zlib => Box::new(flate2::read::ZlibDecoder::new(data)),
            Gunzip::Raw => Box::new(flate2::read::DeflateDecoder::new(data)),
        };
        if reader.take(max_output as u64 + 1).read_to_end(&mut out).is_err() {
            continue;
        }
        if out.len() <= max_output {
            return Ok(out);
        }
        // zlib's maxOutputLength: the ceiling is a hard failure, not "this is
        // not gzip, try the next decoder".
        return Err(too_large());
    }
    Err("payload is not deflated".into())
}

#[derive(Clone, Copy)]
enum Gunzip {
    Gz,
    Zlib,
    Raw,
}

fn gunzip_strict(data: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    gunzip_auto(data, max_output)
}

fn compress_zlib(data: &[u8]) -> Vec<u8> {
    // fflate.compressSync: zlib-wrapped deflate.
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}
fn compress_raw(data: &[u8]) -> Vec<u8> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), Compression::new(3));
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn inflate_raw(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let decoder = flate2::read::DeflateDecoder::new(data);
    decoder
        .take((MAX_EXPANDED_BYTES + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    if out.len() > MAX_EXPANDED_BYTES {
        return Err(too_large());
    }
    Ok(out)
}

/// JS falsiness (`!value`) for the values JSON can carry.
fn js_falsy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::Number(n)) => n.as_f64().map(|f| f == 0.0).unwrap_or(false),
        Some(Value::String(s)) => s.is_empty(),
        _ => false,
    }
}

const PRESET_TEMPLATE_JSON: &str = include_str!("preset_template.json");

pub fn preset_template() -> Value {
    serde_json::from_str(PRESET_TEMPLATE_JSON).unwrap()
}

fn ensure_bot_preset_ids(db: &mut Value) {
    if let Some(presets) = db.get_mut("botPresets").and_then(|p| p.as_array_mut()) {
        for preset in presets.iter_mut() {
            let Some(obj) = preset.as_object_mut() else { continue };
            let has_id = obj
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if !has_id {
                obj.insert("id".into(), Value::String(uuid::Uuid::new_v4().to_string()));
            }
        }
    }
}

#[derive(Clone)]
struct Block {
    name: String,
    block_type: u8,
    content: String,
}

pub struct DecodeReport {
    pub on_block_errors: Vec<(String, u8, String)>,
}

/// `data` is the payload AFTER the 9-byte RISUSAVE magic — the caller strips it.
/// `Err` only for the size ceiling (utils.cjs rethrows `ERR_BUFFER_TOO_LARGE`
/// instead of reporting it as a per-block error); a block that merely fails to
/// decompress is reported and skipped.
fn decode_blocks(data: &[u8], on_block_error: &mut dyn FnMut(String, u8, String)) -> Result<(Vec<Block>, usize), String> {
    let mut blocks = Vec::new();
    let mut decoded_bytes: usize = 0;
    let mut offset = 0;
    while offset < data.len() {
        let mut name = String::new();
        let mut block_type = 255u8;
        if offset + 3 > data.len() {
            on_block_error(name.clone(), block_type, "Truncated block header".into());
            break;
        }
        // utils.cjs `offset + 3 > data.length` guard on the name-length byte.
        block_type = data[offset];
        let compression = data[offset + 1] == 1;
        offset += 2;
        let name_length = data[offset] as usize;
        offset += 1;
        if offset + name_length + 4 > data.len() {
            on_block_error(name.clone(), block_type, "Truncated block name or length".into());
            break;
        }
        name = String::from_utf8_lossy(&data[offset..offset + name_length]).into_owned();
        offset += name_length;
        let length = u32::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;
        if offset.checked_add(length).is_none_or(|end| end > data.len()) {
            on_block_error(name.clone(), block_type, "Truncated block payload".into());
            break;
        }
        let block_data = &data[offset..offset + length];
        offset += length;
        let remaining = MAX_EXPANDED_BYTES.saturating_sub(decoded_bytes);
        let content_bytes = if compression {
            match gunzip_auto(block_data, remaining) {
                Ok(bytes) => bytes,
                // utils.cjs: a block whose gunzip hit maxOutputLength aborts
                // the whole decode; only other failures are reported + skipped.
                Err(e) if is_too_large(&e) => return Err(e),
                Err(e) => {
                    on_block_error(name.clone(), block_type, e);
                    continue;
                }
            }
        } else {
            block_data.to_vec()
        };
        // utils.cjs counts every block's expanded length, compressed or not,
        // against one ceiling for the whole file.
        decoded_bytes = decoded_bytes.saturating_add(content_bytes.len());
        if decoded_bytes > MAX_EXPANDED_BYTES {
            return Err(too_large());
        }
        blocks.push(Block {
            name,
            block_type,
            content: String::from_utf8_lossy(&content_bytes).into_owned(),
        });
    }
    Ok((blocks, decoded_bytes))
}

fn apply_blocks(
    blocks: &mut Vec<Block>,
    mut total_decoded_bytes: usize,
    on_block_error: &mut dyn FnMut(String, u8, String),
    resolve_remote: &mut Option<&mut dyn FnMut(String, u8) -> Option<Vec<u8>>>,
) -> Result<Value, String> {
    let mut db = serde_json::Map::new();
    let mut chat_records: Vec<Value> = Vec::new();
    let mut resolved_remotes: std::collections::HashSet<String> = std::collections::HashSet::new();
    const MAX_RESOLVED_REMOTES: usize = 10000;

    let mut i = 0;
    while i < blocks.len() {
        let block = blocks[i].clone();
        let result: Result<(), String> = (|| -> Result<(), String> {
            match block.block_type {
            RISU_SAVE_TYPE_ROOT => {
                let root: Value = serde_json::from_str(&block.content).map_err(|e| e.to_string())?;
                if let Some(root_map) = root.as_object() {
                    for (k, v) in root_map {
                        // utils.cjs `if (!db[rootKey] && !rootKey.startsWith('__'))`:
                        // an existing but falsy member is overwritten, not kept.
                        if js_falsy(db.get(k))
                            && !k.starts_with("__")
                            && k != "constructor"
                            && k != "prototype"
                        {
                            db.insert(k.clone(), v.clone());
                        }
                    }
                }
                Ok(())
            }
            RISU_SAVE_TYPE_CHAT => {
                let record: Value = serde_json::from_str(&block.content).map_err(|e| e.to_string())?;
                chat_records.push(record);
                Ok(())
            }
            RISU_SAVE_TYPE_CHARACTER_WITH_CHAT | RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT => {
                let character: Value = serde_json::from_str(&block.content).map_err(|e| e.to_string())?;
                // utils.cjs: `if (!Array.isArray(db.characters)) db.characters = []`
                // \u2014 a ROOT carrying `characters: null` must not swallow every block.
                if !db.get("characters").is_some_and(Value::is_array) {
                    db.insert("characters".to_string(), Value::Array(Vec::new()));
                }
                if let Some(chars) = db.get_mut("characters").and_then(|c| c.as_array_mut()) {
                    chars.push(character);
                }
                Ok(())
            }
            RISU_SAVE_TYPE_BOTPRESET => {
                db.insert("botPresets".into(), serde_json::from_str(&block.content).map_err(|e| e.to_string())?);
                Ok(())
            }
            RISU_SAVE_TYPE_MODULES => {
                db.insert("modules".into(), serde_json::from_str(&block.content).map_err(|e| e.to_string())?);
                Ok(())
            }
            RISU_SAVE_TYPE_PLUGINS => {
                db.insert("plugins".into(), serde_json::from_str(&block.content).map_err(|e| e.to_string())?);
                Ok(())
            }
            RISU_SAVE_TYPE_LOADOUTS => {
                db.insert("loadouts".into(), serde_json::from_str(&block.content).map_err(|e| e.to_string())?);
                Ok(())
            }
            RISU_SAVE_TYPE_PLUGIN_STORAGE => {
                if !block.content.is_empty() {
                    db.insert("pluginCustomStorage".into(), serde_json::from_str(&block.content).map_err(|e| e.to_string())?);
                }
                Ok(())
            }
            RISU_SAVE_TYPE_ROOT_COMPONENT => {
                let component: Value = serde_json::from_str(&block.content).map_err(|e| e.to_string())?;
                let key_ok = component.get("key").and_then(|k| k.as_str()).map(|k| {
                    k != "__proto__" && k != "constructor" && k != "prototype"
                });
                if key_ok == Some(true) {
                    let key = component["key"].as_str().unwrap().to_string();
                    db.insert(key, component.get("data").cloned().unwrap_or(Value::Null));
                }
                Ok(())
            }
            RISU_SAVE_TYPE_REMOTE => {
                if resolve_remote.is_some() {
                    // utils.cjs bounds remote bodies the same way it does block
                    // payloads; a resolver returning gigabytes must not pass.
                    let info: Value = serde_json::from_str(&block.content).map_err(|e| e.to_string())?;
                    let name = info.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                    let remote_type = info.get("type").and_then(|t| t.as_u64()).unwrap_or(0) as u8;
                    if !name.is_empty()
                        && !name.contains("..")
                        && !name.contains('/')
                        && !name.contains('\\')
                        && !name.contains('\0')
                        && !resolved_remotes.contains(&name)
                        && resolved_remotes.len() < MAX_RESOLVED_REMOTES
                    {
                        resolved_remotes.insert(name.clone());
                        let f = resolve_remote.as_mut().unwrap();
                        if let Some(resolved) = f(name.clone(), remote_type) {
                            total_decoded_bytes = total_decoded_bytes.saturating_add(resolved.len());
                            if resolved.len() > MAX_EXPANDED_BYTES || total_decoded_bytes > MAX_EXPANDED_BYTES {
                                return Err(too_large());
                            }
                            blocks.push(Block {
                                name,
                                block_type: remote_type,
                                content: String::from_utf8_lossy(&resolved).into_owned(),
                            });
                        }
                    }
                }
                Ok(())
            }
            // KV (12) and CONFIG (0): reported / skipped.
            _ => Ok(()),
        }
        })();
        if let Err(message) = result {
            if is_too_large(&message) {
                return Err(message);
            }
            on_block_error(block.name.clone(), block.block_type, message.clone());
            if block.block_type == RISU_SAVE_TYPE_ROOT {
                return Err(format!("Failed to decode root block: {message}"));
            }
        }
        i += 1;
    }

    let mut db = Value::Object(db);
    if !db.get("characters").is_some_and(Value::is_array) {
        db.as_object_mut().unwrap().insert("characters".into(), Value::Array(Vec::new()));
    }
    if let Some(characters) = db.get_mut("characters").and_then(Value::as_array_mut) {
        attach_split_chats(characters, &chat_records);
    }
    let needs_preset = db
        .get("botPresets")
        .and_then(|p| p.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(true);
    if needs_preset {
        let map = db.as_object_mut().unwrap();
        map.insert("botPresets".into(), Value::Array(vec![preset_template()]));
        map.insert("botPresetsId".into(), Value::Number(0.into()));
    }
    ensure_bot_preset_ids(&mut db);
    Ok(db)
}

/// Clone `record["chat"]` with `chat.id` backfilled from `record["chatId"]` if null/missing.
fn materialize_split_chat(record: &Value) -> Value {
    let chat_id = record["chatId"].as_str().unwrap_or("");
    let mut chat = record["chat"].clone();
    if let Some(chat_obj) = chat.as_object_mut() {
        if chat_obj.get("id").is_none_or(Value::is_null) {
            chat_obj.insert("id".into(), Value::String(chat_id.to_string()));
        }
    }
    chat
}

fn is_valid_chat_page(value: Option<&Value>, chats_len: usize) -> bool {
    value
        .and_then(|v| {
            if let Some(u) = v.as_u64() {
                usize::try_from(u).ok()
            } else if let Some(i) = v.as_i64() {
                usize::try_from(i).ok()
            } else if let Some(f) = v.as_f64() {
                (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < usize::MAX as f64)
                    .then_some(f as usize)
            } else {
                None
            }
        })
        .is_some_and(|p| p < chats_len)
}

/// Mirror `server/node/splitChats.mjs` `attachSplitChats`: reassemble upstream
/// type-3 `CHAT` blocks onto their characters in marker order and recover orphans.
fn attach_split_chats(characters: &mut Vec<Value>, records: &[Value]) {
    let mut by_owner: IndexMap<String, Vec<usize>> = IndexMap::new();
    for (idx, record) in records.iter().enumerate() {
        let Some(cha_id) = record.get("chaId").and_then(Value::as_str) else { continue };
        let Some(_) = record.get("chatId").and_then(Value::as_str) else { continue };
        if !record.get("chat").is_some_and(Value::is_object) {
            continue;
        }
        by_owner.entry(cha_id.to_string()).or_default().push(idx);
    }

    let mut attached = vec![false; records.len()];
    for character in characters.iter_mut() {
        let Some(char_obj) = character.as_object_mut() else { continue };
        let split_ids: Option<Vec<String>> = match char_obj.get("chats").and_then(Value::as_object) {
            Some(marker) if marker.get("__risuSplitChats").and_then(Value::as_f64) == Some(1.0) => Some(
                marker
                    .get("ids")
                    .and_then(Value::as_array)
                    .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default(),
            ),
            _ => None,
        };
        let rows: Vec<usize> = char_obj
            .get("chaId")
            .and_then(Value::as_str)
            .and_then(|id| by_owner.get(id))
            .cloned()
            .unwrap_or_default();
        if split_ids.is_none() && rows.is_empty() {
            continue;
        }

        let mut used: HashSet<usize> = HashSet::new();
        if let Some(ids) = split_ids {
            let mut by_id: HashMap<&str, VecDeque<usize>> = HashMap::new();
            for &idx in &rows {
                let chat_id = records[idx]["chatId"].as_str().unwrap_or("");
                by_id.entry(chat_id).or_default().push_back(idx);
            }
            let assembled: Vec<Value> = ids
                .into_iter()
                .map(|id| {
                    if let Some(idx) = by_id.get_mut(id.as_str()).and_then(VecDeque::pop_front) {
                        used.insert(idx);
                        attached[idx] = true;
                        materialize_split_chat(&records[idx])
                    } else {
                        json!({
                            "id": id,
                            "name": "Chat (failed to load)",
                            "note": "",
                            "localLore": [],
                            "message": [{
                                "role": "char",
                                "time": now_ms(),
                                "data": format!("[Chat data could not be loaded. Chat ID: {id}. It may still be recoverable from a backup.]"),
                            }],
                        })
                    }
                })
                .collect();
            char_obj.insert("chats".into(), Value::Array(assembled));
        }

        if !char_obj.get("chats").is_some_and(Value::is_array) {
            char_obj.insert("chats".into(), Value::Array(Vec::new()));
        }
        {
            let chats_arr = char_obj.get_mut("chats").and_then(Value::as_array_mut).unwrap();
            for &idx in &rows {
                if !used.contains(&idx) && !attached[idx] {
                    used.insert(idx);
                    attached[idx] = true;
                    chats_arr.push(materialize_split_chat(&records[idx]));
                }
            }
        }
        let chats_len = char_obj.get("chats").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        if !is_valid_chat_page(char_obj.get("chatPage"), chats_len) {
            char_obj.insert("chatPage".into(), json!(0));
        }
    }

    for (cha_id, rows) in &by_owner {
        let orphan_chats: Vec<Value> = rows
            .iter()
            .copied()
            .filter(|&idx| !attached[idx])
            .map(|idx| materialize_split_chat(&records[idx]))
            .collect();
        if orphan_chats.is_empty() {
            continue;
        }
        characters.push(json!({
            "chaId": cha_id,
            "type": "character",
            "name": "Recovered chats",
            "desc": format!("Original character ID: {cha_id}"),
            "image": "",
            "firstMessage": "",
            "chatPage": 0,
            "chats": orphan_chats,
        }));
    }
}

fn has_block(data: &[u8], target: u8) -> bool {
    if data.len() < MAGIC_RISUSAVE_HEADER.len() {
        return false;
    }
    if check_header(data) != "risusave" {
        return false;
    }
    let mut offset = MAGIC_RISUSAVE_HEADER.len();
    while offset + 7 <= data.len() {
        let block_type = data[offset];
        let name_length = data[offset + 2] as usize;
        let length_offset = offset + 3 + name_length;
        if length_offset + 4 > data.len() {
            break;
        }
        let block_length = u32::from_le_bytes([
            data[length_offset],
            data[length_offset + 1],
            data[length_offset + 2],
            data[length_offset + 3],
        ]) as usize;
        if block_type == target {
            return true;
        }
        let Some(next) = length_offset.checked_add(4).and_then(|o| o.checked_add(block_length)) else {
            break;
        };
        offset = next;
    }
    false
}

pub fn has_remote_blocks(data: &[u8]) -> bool {
    has_block(data, RISU_SAVE_TYPE_REMOTE)
}

pub fn has_split_chat_blocks(data: &[u8]) -> bool {
    has_block(data, RISU_SAVE_TYPE_CHAT) || has_block(data, RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT)
}

/// decodeRisuSave with remote resolution. `resolve_remote(name, type)` may
/// mutate captured state (it borrows the caller's closure).
pub fn decode_risu_save(data: &[u8]) -> Result<Value, String> {
    // slow-decode-preload.cjs: let a test see a decode under way.
    if crate::db::test_flag("slow-decode") {
        let _ = std::fs::write("decode-entered", "");
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let mut report = Vec::new();
    decode_risu_save_with(data, None, &mut report)
}

pub fn decode_risu_save_with(
    data: &[u8],
    resolve_remote: Option<&mut dyn FnMut(String, u8) -> Option<Vec<u8>>>,
    on_block_error: &mut Vec<(String, u8, String)>,
) -> Result<Value, String> {
    let mut db = match decode_risu_save_inner(data, resolve_remote, on_block_error) {
        Ok(db) => db,
        Err(first) => {
            // utils.cjs rethrows `ERR_BUFFER_TOO_LARGE` before its fallbacks:
            // retrying a bomb through more decompressors only costs memory.
            if is_too_large(&first) {
                return Err(first);
            }
            decode_risu_save_fallback(data, first)?
        }
    };
    ensure_bot_preset_ids(&mut db);
    Ok(db)
}

fn decode_risu_save_fallback(data: &[u8], first: String) -> Result<Value, String> {
    // Lenient fallbacks (utils.cjs): "\0\0RISU" prefix, raw inflate,
    // msgpack or JSON of the buffer.
    let prefix = b"\0\0RISU";
    if data.len() >= prefix.len() && data[..prefix.len()] == prefix[..] {
        if let Some(v) = msgpack::decode(&data[prefix.len()..]) {
            return Ok(v);
        }
    }
    // utils.cjs: fflate.decompressSync accepts zlib AND gzip, then JSON,
    // then msgpack. A bare gzip stream carries no magic header, so it
    // only lands here.
    let inflated: [Box<dyn Read>; 2] = [
        Box::new(flate2::read::ZlibDecoder::new(data)),
        Box::new(flate2::read::MultiGzDecoder::new(data)),
    ];
    for inflate in inflated {
        // boundedDecompress: maxOutputLength 256 MiB — a bomb must not
        // be inflated past the ceiling here either.
        let mut buf = Vec::new();
        if inflate.take((MAX_EXPANDED_BYTES + 1) as u64).read_to_end(&mut buf).is_err() {
            continue;
        }
        if buf.len() > MAX_EXPANDED_BYTES {
            return Err(too_large());
        }
        if let Ok(text) = std::str::from_utf8(&buf) {
            if let Ok(v) = serde_json::from_str::<Value>(text) {
                return Ok(v);
            }
        }
        if let Some(v) = msgpack::decode(&buf) {
            return Ok(v);
        }
    }
    Err(first)
}

fn decode_risu_save_inner(
    data: &[u8],
    resolve_remote: Option<&mut dyn FnMut(String, u8) -> Option<Vec<u8>>>,
    on_block_error: &mut Vec<(String, u8, String)>,
) -> Result<Value, String> {
    match check_header(data) {
        "compressed" => {
            let body = gunzip_strict(&data[11..], MAX_EXPANDED_BYTES)?;
            msgpack::decode(&body).ok_or_else(|| "compressed payload is not msgpack".to_string())
        }
        "raw" => {
            let body = if data[..11] == MAGIC_HEADER[..] { &data[11..] } else { data };
            match msgpack::decode(body) {
                // Plain-JSON bodies (curl smoke tests, older writers) pass through.
                Some(v) if v.is_object() || v.is_array() => Ok(v),
                _ => serde_json::from_slice(body).map_err(|_| "raw payload is not msgpack".to_string()),
            }
        }
        "stream" => {
            let body = gunzip_strict(&data[11..], MAX_EXPANDED_BYTES)?;
            msgpack::decode(&body).ok_or_else(|| "stream payload is not msgpack".to_string())
        }
        "risusave" => {
            let mut report = std::mem::take(on_block_error);
            let (mut blocks, decoded_bytes) = match decode_blocks(&data[9..], &mut |name, ty, err| {
                report.push((name, ty, err));
            }) {
                Ok(blocks) => blocks,
                Err(e) => {
                    *on_block_error = report;
                    return Err(e);
                }
            };
            let mut resolver = resolve_remote;
            let db = apply_blocks(&mut blocks, decoded_bytes, &mut |name, ty, err| {
                report.push((name, ty, err));
            }, &mut resolver);
            *on_block_error = report;
            db
        }
        _ => {
            // unpackr.decode(data) of the whole buffer; plain JSON passes through.
            match msgpack::decode(data) {
                Some(v) if v.is_object() || v.is_array() => Ok(v),
                _ => serde_json::from_slice(data).map_err(|_| "data is not msgpack".to_string()),
            }
        }
    }
}

pub fn encode_risu_save_legacy(value: &Value) -> Vec<u8> {
    // utils.cjs encodeRisuSaveLegacy packs the document as-is: filling presets
    // here would hand the client a fresh UUID on every read, so the hash the
    // client computes over what it read never matches the server's document.
    // Preset ids are normalised at the decode boundary instead.
    let mut out = Vec::with_capacity(11 + 64);
    out.extend_from_slice(&MAGIC_HEADER);
    out.extend_from_slice(&msgpack::encode(value));
    out
}

pub fn encode_risu_save_compressed(value: &Value) -> Vec<u8> {
    let encoded = msgpack::encode(value);
    let compressed = compress_zlib(&encoded);
    let mut out = Vec::with_capacity(11 + compressed.len());
    out.extend_from_slice(&MAGIC_COMPRESSED_HEADER);
    out.extend_from_slice(&compressed);
    out
}

/// Asset manifest items: JSON tuples, deflate-raw payload + sha256.
pub fn manifest_encode_items(items: &Value) -> Result<(Vec<u8>, Vec<u8>, String), String> {
    let raw = serde_json::to_vec(items).map_err(|e| e.to_string())?;
    let hash = sha256_hex(&raw);
    let payload = compress_raw(&raw);
    Ok((raw, payload, hash))
}

pub fn manifest_decode_items(payload: &[u8], expected_hash: &str) -> Result<(Value, usize), String> {
    let raw = inflate_raw(payload)?;
    let hash = sha256_hex(&raw);
    if !expected_hash.is_empty() && hash != expected_hash {
        return Err(format!("Asset manifest checksum mismatch: expected {expected_hash}, got {hash}"));
    }
    let items: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    Ok((items, raw.len()))
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn md5_hex(data: &[u8]) -> String {
    use md5::Digest;
    let mut hasher = md5::Md5::new();
    hasher.update(data);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Re-export for state wiring: decode against kv remotes.
pub fn decode_with_remotes(db: &SharedDb, data: &[u8]) -> Result<Value, String> {
    let mut on_block_error = Vec::new();
    let mut resolve = |name: String, _ty: u8| {
        let key = format!("remotes/{name}.local.bin");
        db.kv_get(&key)
    };
    decode_risu_save_with(data, Some(&mut resolve), &mut on_block_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One RisuSave block (after the magic) flagged gzip-compressed.
    fn block(block_type: u8, name: &str, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![block_type, 1, name.len() as u8];
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn save(blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut out = MAGIC_RISUSAVE_HEADER.to_vec();
        for b in blocks {
            out.extend_from_slice(b);
        }
        out
    }

    #[test]
    fn corrupt_gzip_block_is_reported_and_the_rest_decodes() {
        // mirrors server/node/risuSaveGzip.test.ts
        let not_gzip = b"this is not a gzip stream at all";
        let data = save(&[
            block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"username":"kept"}"#)),
            block(RISU_SAVE_TYPE_CHARACTER_WITH_CHAT, "broken", not_gzip),
            block(RISU_SAVE_TYPE_CHARACTER_WITH_CHAT, "char-1", &gzip(br#"{"chaId":"char-1","name":"Alice","chats":[]}"#)),
        ]);
        let mut damaged: Vec<(String, u8, String)> = Vec::new();
        let db = decode_risu_save_with(&data, None, &mut damaged).unwrap();
        assert_eq!(damaged.iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>(), vec!["broken"]);
        assert_eq!(db["username"], "kept");
        assert_eq!(db["characters"][0]["name"], "Alice");
    }

    #[test]
    fn corrupt_stream_compressed_save_fails() {
        // mirrors the second risuSaveGzip.test.ts case
        let mut data = MAGIC_STREAM_COMPRESSED_HEADER.to_vec();
        data.extend_from_slice(b"this is not a gzip stream at all");
        assert!(decode_risu_save(&data).is_err());
    }

    #[test]
    fn expanded_budget_is_shared_across_all_blocks() {
        // 27 blocks × 10 MiB = 270 MiB of expanded output from a tiny
        // compressed payload: the cumulative 256 MiB ceiling must fail it.
        let ten_mib = vec![0u8; 10 * 1024 * 1024];
        let compressed = gzip(&ten_mib);
        let blocks: Vec<Vec<u8>> = (0..27).map(|i| block(0, &format!("pad-{i}"), &compressed)).collect();
        let data = save(&blocks);
        let mut damaged = Vec::new();
        let err = decode_risu_save_with(&data, None, &mut damaged).unwrap_err();
        assert!(err.starts_with(ERR_BUFFER_TOO_LARGE), "{err}");
    }

    #[test]
    fn oversized_single_block_fails_hard() {
        // One block whose own gunzip output passes the ceiling aborts the whole
        // decode (utils.cjs rethrows ERR_BUFFER_TOO_LARGE instead of reporting
        // it through onBlockError).
        let big = vec![0u8; MAX_EXPANDED_BYTES + 1];
        let compressed = gzip(&big);
        let data = save(&[block(0, "bomb", &compressed)]);
        let mut damaged = Vec::new();
        let err = decode_risu_save_with(&data, None, &mut damaged).unwrap_err();
        assert!(err.starts_with(ERR_BUFFER_TOO_LARGE), "{err}");
        assert!(damaged.is_empty(), "a ceiling hit is not a per-block error: {damaged:?}");
    }

    #[test]
    fn root_block_falsy_members_are_overwritten() {
        // utils.cjs `if (!db[rootKey])` — an existing falsy value is replaced.
        let data = save(&[
            block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"count":0,"empty":"","username":"first"}"#)),
            block(RISU_SAVE_TYPE_ROOT, "root2", &gzip(br#"{"count":7,"empty":"x","username":"second"}"#)),
        ]);
        let mut damaged = Vec::new();
        let db = decode_risu_save_with(&data, None, &mut damaged).unwrap();
        assert_eq!(db["count"], 7);
        assert_eq!(db["empty"], "x");
        assert_eq!(db["username"], "first");
    }

    #[test]
    fn legacy_roundtrip() {
        let v = serde_json::json!({ "characters": [{ "chaId": "a", "chats": [{ "id": "c1", "message": [{"data": "hi"}] }] }] });
        let enc = encode_risu_save_legacy(&v);
        assert_eq!(check_header(&enc), "raw");
        let mut dec = decode_risu_save(&enc).unwrap();
        // decode back-fills botPresets (utils.cjs), so strip before comparing.
        if let Some(m) = dec.as_object_mut() { m.remove("botPresets"); m.remove("botPresetsId"); }
        assert_eq!(dec, v);
    }

    #[test]
    fn compressed_roundtrip() {
        let v = serde_json::json!({ "a": [1,2,3], "b": "x".repeat(1000) });
        let enc = encode_risu_save_compressed(&v);
        assert_eq!(check_header(&enc), "compressed");
        let mut dec = decode_risu_save(&enc).unwrap();
        // decode back-fills botPresets (utils.cjs), so strip before comparing.
        if let Some(m) = dec.as_object_mut() { m.remove("botPresets"); m.remove("botPresetsId"); }
        assert_eq!(dec, v);
    }

    #[test]
    fn preset_ids_filled() {
        // utils.cjs ensureBotPresetIds: every preset gets an id at the decode
        // boundary. The encoder packs the database as it stands.
        let v = serde_json::json!({ "characters": [], "botPresets": [{ "name": "p" }] });
        let enc = encode_risu_save_legacy(&v);
        let dec = decode_risu_save(&enc).unwrap();
        let presets = dec["botPresets"].as_array().unwrap();
        assert_eq!(presets.len(), 1);
        assert!(presets[0]["id"].as_str().unwrap().contains('-'));
        // The RISUSAVE path back-fills a missing preset list (utils.cjs
        // RisuSaveDecoder.decode), the legacy paths do not.
        let plain = decode_risu_save(&encode_risu_save_legacy(&serde_json::json!({ "characters": [] }))).unwrap();
        assert!(plain.get("botPresets").is_none());
    }

    #[test]
    fn split_chats_reassemble_in_marker_order_and_append_unattached() {
        let data = save(&[
            block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"username":"test","splitChatSaving":true}"#)),
            block(RISU_SAVE_TYPE_CHAT, "chat-a-first", &gzip(br#"{"v":1,"chaId":"a","chatId":"first","chat":{"name":"first","message":[{"role":"char","data":"first"}]}}"#)),
            block(RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT, "a", &gzip(br#"{"chaId":"a","name":"Alice","type":"character","chatPage":1,"chats":{"__risuSplitChats":1,"ids":["second","first"]}}"#)),
            block(RISU_SAVE_TYPE_CHAT, "chat-a-second", &gzip(br#"{"v":1,"chaId":"a","chatId":"second","chat":{"id":"second","name":"second","message":[{"role":"char","data":"second"}]}}"#)),
            block(RISU_SAVE_TYPE_CHAT, "chat-a-extra", &gzip(br#"{"v":1,"chaId":"a","chatId":"extra","chat":{"id":"extra","name":"extra","message":[{"role":"char","data":"extra"}]}}"#)),
        ]);
        assert!(has_split_chat_blocks(&data));
        let db = decode_risu_save(&data).unwrap();
        let alice = &db["characters"][0];
        assert_eq!(alice["chatPage"], 1);
        let ids: Vec<(&str, &str)> = alice["chats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["id"].as_str().unwrap(), c["message"][0]["data"].as_str().unwrap()))
            .collect();
        assert_eq!(ids, vec![("second", "second"), ("first", "first"), ("extra", "extra")]);
    }

    #[test]
    fn split_chats_missing_block_creates_placeholder_and_clamps_chat_page() {
        let data = save(&[
            block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"username":"test"}"#)),
            block(RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT, "a", &gzip(br#"{"chaId":"a","name":"Alice","type":"character","chatPage":99,"chats":{"__risuSplitChats":1,"ids":["missing-id"]}}"#)),
        ]);
        let db = decode_risu_save(&data).unwrap();
        let alice = &db["characters"][0];
        assert_eq!(alice["chatPage"], 0);
        let chat = &alice["chats"][0];
        assert_eq!(chat["id"], "missing-id");
        assert_eq!(chat["name"], "Chat (failed to load)");
        assert!(chat["message"][0]["data"].as_str().unwrap().contains("missing-id"));
    }

    #[test]
    fn split_chats_recovers_orphans_without_character_block() {
        let data = save(&[
            block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"username":"test"}"#)),
            block(RISU_SAVE_TYPE_CHAT, "chat-lost-1", &gzip(br#"{"v":1,"chaId":"lost-char","chatId":"c1","chat":{"name":"Orphan","message":[{"role":"char","data":"orphan"}]}}"#)),
        ]);
        let db = decode_risu_save(&data).unwrap();
        let chars = db["characters"].as_array().unwrap();
        assert_eq!(chars.len(), 1);
        assert_eq!(chars[0]["chaId"], "lost-char");
        assert_eq!(chars[0]["name"], "Recovered chats");
        assert_eq!(chars[0]["desc"], "Original character ID: lost-char");
        assert_eq!(chars[0]["chats"][0]["id"], "c1");
    }

    #[test]
    fn split_chats_duplicate_owners_and_non_split_detection() {
        let data = save(&[
            block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"username":"test"}"#)),
            block(RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT, "a1", &gzip(br#"{"chaId":"dup","name":"First","type":"character","chatPage":-1,"chats":{"__risuSplitChats":1,"ids":["c1"]}}"#)),
            block(RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT, "a2", &gzip(br#"{"chaId":"dup","name":"Second","type":"character","chatPage":0,"chats":{"__risuSplitChats":1,"ids":["c1"]}}"#)),
            block(RISU_SAVE_TYPE_CHAT, "c1", &gzip(br#"{"v":1,"chaId":"dup","chatId":"c1","chat":{"id":"c1","name":"Shared","message":[]}}"#)),
            block(RISU_SAVE_TYPE_CHAT, "c2", &gzip(br#"{"v":1,"chaId":"dup","chatId":"c2","chat":{"id":"c2","name":"Extra","message":[]}}"#)),
        ]);
        let db = decode_risu_save(&data).unwrap();
        let chars = db["characters"].as_array().unwrap();
        assert_eq!(chars.len(), 2);
        assert_eq!(chars[0]["chatPage"], 0);
        assert_eq!(chars[0]["chats"].as_array().unwrap().len(), 2);
        assert_eq!(chars[1]["chats"].as_array().unwrap().len(), 1);
        assert_eq!(chars[1]["chats"][0]["id"], "c1");

        let legacy_only = save(&[
            block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"username":"test"}"#)),
            block(RISU_SAVE_TYPE_CHARACTER_WITH_CHAT, "c", &gzip(br#"{"chaId":"c","name":"Legacy","chats":[]}"#)),
        ]);
        assert!(!has_split_chat_blocks(&legacy_only));
        assert!(!has_split_chat_blocks(&encode_risu_save_legacy(&serde_json::json!({ "characters": [] }))));
    }

    #[test]
    fn corrupt_json_block_reports_error_and_lenient_risu_prefix_decodes() {
        let gzip = |body: &[u8]| {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut enc, body).unwrap();
            enc.finish().unwrap()
        };
        let block = |ty: u8, name: &str, payload: &[u8]| {
            let mut b = vec![ty, 1u8, name.len() as u8];
            b.extend_from_slice(name.as_bytes());
            b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            b.extend_from_slice(payload);
            b
        };
        let mut with_corrupt_char = b"RISUSAVE\0".to_vec();
        with_corrupt_char.extend_from_slice(&block(RISU_SAVE_TYPE_ROOT, "root", &gzip(br#"{"username":"ok"}"#)));
        with_corrupt_char.extend_from_slice(&block(
            RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT,
            "bad-char",
            &gzip(b"{not json"),
        ));
        let mut errors = Vec::new();
        let db = decode_risu_save_with(&with_corrupt_char, None, &mut errors).unwrap();
        assert_eq!(db["username"], "ok");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "bad-char");
        assert_eq!(errors[0].1, RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT);

        let mut prefixed = b"\0\0RISU".to_vec();
        prefixed.extend_from_slice(&crate::msgpack::encode(&serde_json::json!({
            "botPresets": [{ "name": "Fallback" }]
        })));
        let fallback_db = decode_risu_save(&prefixed).unwrap();
        let preset_id = fallback_db["botPresets"][0]["id"].as_str().unwrap();
        assert!(!preset_id.is_empty());
    }

    #[test]
    fn root_block_skips_prototype_pollution_keys() {
        let gzip = |body: &[u8]| {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut enc, body).unwrap();
            enc.finish().unwrap()
        };
        let mut data = b"RISUSAVE\0".to_vec();
        data.extend_from_slice(&block(
            RISU_SAVE_TYPE_ROOT,
            "root",
            &gzip(br#"{"__proto__":{"polluted":true},"constructor":{"bad":1},"prototype":{"bad":2},"username":"safe"}"#),
        ));
        let db = decode_risu_save(&data).unwrap();
        let obj = db.as_object().unwrap();
        assert!(!obj.contains_key("__proto__"));
        assert!(!obj.contains_key("constructor"));
        assert!(!obj.contains_key("prototype"));
        assert_eq!(obj.get("username").and_then(Value::as_str), Some("safe"));
    }
}