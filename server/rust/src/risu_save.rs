//! RisuSave container formats (utils.cjs): magic-header decode across raw /
//! compressed / stream / risusave block layouts, legacy msgpack encode, and
//! the shared preset template.

use crate::msgpack;
use crate::state::SharedDb;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde_json::Value;
use std::io::Read;
use std::io::Write;

pub const MAGIC_HEADER: [u8; 11] = [0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7];
pub const MAGIC_COMPRESSED_HEADER: [u8; 11] = [0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 8];
pub const MAGIC_STREAM_COMPRESSED_HEADER: [u8; 11] = [0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 9];
pub const MAGIC_RISUSAVE_HEADER: [u8; 9] = *b"RISUSAVE\0";

const RISU_SAVE_TYPE_ROOT: u8 = 1;
const RISU_SAVE_TYPE_CHARACTER_WITH_CHAT: u8 = 2;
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
        return Err("gunzip output too large".into());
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
    let mut decoder = flate2::read::DeflateDecoder::new(data);
    decoder
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(out)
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
fn decode_blocks(data: &[u8], on_block_error: &mut dyn FnMut(String, u8, String)) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let mut name = String::new();
        let mut block_type = 255u8;
        if offset + 3 > data.len() {
            on_block_error(name.clone(), block_type, "Truncated block header".into());
            break;
        }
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
        if offset + length > data.len() {
            on_block_error(name.clone(), block_type, "Truncated block payload".into());
            break;
        }
        let block_data = &data[offset..offset + length];
        offset += length;
        let content_bytes = if compression {
            match gunzip_auto(block_data, 512 * 1024 * 1024) {
                Ok(bytes) => bytes,
                Err(e) => {
                    on_block_error(name.clone(), block_type, e);
                    continue;
                }
            }
        } else {
            block_data.to_vec()
        };
        blocks.push(Block {
            name,
            block_type,
            content: String::from_utf8_lossy(&content_bytes).into_owned(),
        });
    }
    blocks
}

fn apply_blocks(
    blocks: &mut Vec<Block>,
    on_block_error: &mut dyn FnMut(String, u8, String),
    resolve_remote: &mut Option<&mut dyn FnMut(String, u8) -> Option<Vec<u8>>>,
) -> Result<Value, String> {
    let mut db = serde_json::Map::new();
    let mut resolved_remotes: Vec<String> = Vec::new();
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
                            if !db.contains_key(k) && !k.starts_with("__") {
                                db.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    Ok(())
                }
                RISU_SAVE_TYPE_CHARACTER_WITH_CHAT | RISU_SAVE_TYPE_CHARACTER_WITHOUT_CHAT => {
                    let character: Value = serde_json::from_str(&block.content).map_err(|e| e.to_string())?;
                    db.entry("characters".to_string()).or_insert_with(|| Value::Array(Vec::new()));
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
                        let info: Value = serde_json::from_str(&block.content).map_err(|e| e.to_string())?;
                        let name = info.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
                        let remote_type = info.get("type").and_then(|t| t.as_u64()).unwrap_or(0) as u8;
                        if !name.is_empty()
                            && !resolved_remotes.contains(&name)
                            && resolved_remotes.len() < MAX_RESOLVED_REMOTES
                        {
                            resolved_remotes.push(name.clone());
                            let f = resolve_remote.as_mut().unwrap();
                            if let Some(resolved) = f(name.clone(), remote_type) {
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
            on_block_error(block.name.clone(), block.block_type, message.clone());
            if block.block_type == RISU_SAVE_TYPE_ROOT {
                return Err(format!("Failed to decode root block: {message}"));
            }
        }
        i += 1;
    }

    let mut db = Value::Object(db);
    if db.get("characters").and_then(|c| c.as_array()).is_none() {
        db.as_object_mut().unwrap().insert("characters".into(), Value::Array(Vec::new()));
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

pub fn has_remote_blocks(data: &[u8]) -> bool {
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
        if block_type == RISU_SAVE_TYPE_REMOTE {
            return true;
        }
        offset = length_offset + 4 + block_length;
    }
    false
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
    match decode_risu_save_inner(data, resolve_remote, on_block_error) {
        Ok(mut db) => {
            ensure_bot_preset_ids(&mut db);
            Ok(db)
        }
        Err(first) => {
            // Lenient fallbacks (utils.cjs): "\0\0RISU" prefix, raw inflate,
            // msgpack or JSON of the buffer.
            let prefix = [0u8, 0, 82, 73, 83, 85];
            if data.len() >= prefix.len() && data[..prefix.len()] == prefix {
                if let Some(mut v) = msgpack::decode(&data[prefix.len()..]) {
                    ensure_bot_preset_ids(&mut v);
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
            for mut inflate in inflated {
                let mut buf = Vec::new();
                if inflate.read_to_end(&mut buf).is_err() {
                    continue;
                }
                if let Ok(text) = String::from_utf8(buf.clone()) {
                    if let Ok(mut v) = serde_json::from_str::<Value>(&text) {
                        ensure_bot_preset_ids(&mut v);
                        return Ok(v);
                    }
                }
                if let Some(mut v) = msgpack::decode(&buf) {
                    ensure_bot_preset_ids(&mut v);
                    return Ok(v);
                }
            }
            Err(first)
        }
    }
}

fn decode_risu_save_inner(
    data: &[u8],
    resolve_remote: Option<&mut dyn FnMut(String, u8) -> Option<Vec<u8>>>,
    on_block_error: &mut Vec<(String, u8, String)>,
) -> Result<Value, String> {
    match check_header(data) {
        "compressed" => {
            let body = gunzip_strict(&data[11..], 512 * 1024 * 1024)?;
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
            let body = gunzip_strict(&data[11..], 512 * 1024 * 1024)?;
            msgpack::decode(&body).ok_or_else(|| "stream payload is not msgpack".to_string())
        }
        "risusave" => {
            let mut report = std::mem::take(on_block_error);
            let mut blocks = decode_blocks(&data[9..], &mut |name, ty, err| {
                report.push((name, ty, err));
            });
            let mut resolver = resolve_remote;
            let db = apply_blocks(&mut blocks, &mut |name, ty, err| {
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
    fn decode_risu_prefix_and_fallback_preset_ids() {
        let doc = serde_json::json!({ "characters": [], "botPresets": [{ "name": "p1" }] });
        let mut with_prefix = vec![0u8, 0, b'R', b'I', b'S', b'U'];
        with_prefix.extend_from_slice(&msgpack::encode(&doc));
        let dec = decode_risu_save(&with_prefix).unwrap();
        let presets = dec["botPresets"].as_array().unwrap();
        assert_eq!(presets.len(), 1);
        assert!(presets[0]["id"].as_str().map(|s| !s.is_empty()).unwrap_or(false));

        let compressed_json = compress_zlib(br#"{"characters":[],"botPresets":[{"name":"p2"}]}"#);
        let dec2 = decode_risu_save(&compressed_json).unwrap();
        let presets2 = dec2["botPresets"].as_array().unwrap();
        assert!(presets2[0]["id"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
    }
}