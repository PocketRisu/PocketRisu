//! Inlay assets on the filesystem (server.cjs inlay section): id/ext
//! validation, sidecar metadata `.meta.json`, versioned webp thumbs, data-URI
//! payloads and kv→fs migration.

use crate::state::now_ms;
use base64::Engine;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};

// server.cjs: default `const DEFAULT_INLAY_DIR = path.join(savePath, 'inlays')`.
pub const INLAY_DIR_NAME: &str = "inlays";
pub const INLAY_MIGRATION_MARKER: &str = ".migrated_to_fs";
pub const THUMB_DIR_NAME: &str = ".thumbs";

pub fn default_inlay_dir(save_dir: &Path) -> PathBuf {
    save_dir.join(INLAY_DIR_NAME)
}

pub fn thumb_dir(dir: &Path) -> PathBuf {
    dir.join(THUMB_DIR_NAME)
}

pub fn is_safe_inlay_id(id: &str) -> bool {
    if id.is_empty()
        || id.len() > 200
        || id.starts_with('.')
        || id.ends_with('.')
        || id.ends_with(' ')
        || id.contains("..")
        || id.chars().any(|c| {
            c < ' '
                || c == '\x7f'
                || matches!(
                    c,
                    '/' | '\\' | ':' | '\0' | '<' | '>' | '"' | '|' | '?' | '*'
                )
        })
    {
        return false;
    }
    // Win32 strips trailing spaces from each name segment, so "CON .png"
    // still opens the CON device.
    let stem = id.split('.').next().unwrap_or(id).trim_end_matches(' ');
    !matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn normalize_inlay_ext(ext: &str) -> String {
    let normalized: String = ext
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if normalized.is_empty() {
        "bin".into()
    } else {
        normalized
    }
}

pub fn inlay_file_path(dir: &Path, id: &str, ext: &str) -> Option<PathBuf> {
    if !is_safe_inlay_id(id) {
        return None;
    }
    let name = format!("{}.{}", id, normalize_inlay_ext(ext));
    let path = dir.join(name);
    if path.starts_with(dir) {
        Some(path)
    } else {
        None
    }
}

pub fn inlay_sidecar_path(dir: &Path, id: &str) -> Option<PathBuf> {
    if !is_safe_inlay_id(id) {
        return None;
    }
    Some(dir.join(format!("{id}.meta.json")))
}

pub fn inlay_source_version(mtime_ms: u64, size: u64) -> String {
    format!("{mtime_ms}-{size}")
}

pub fn inlay_thumb_path(dir: &Path, id: &str, version: &str) -> Option<PathBuf> {
    if !is_safe_inlay_id(id) {
        return None;
    }
    let safe_version: String = version.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '.').collect();
    let path = thumb_dir(dir).join(format!("{id}.{safe_version}.webp"));
    if path.starts_with(dir) {
        Some(path)
    } else {
        None
    }
}

pub fn detect_mime(buf: &[u8]) -> &'static str {
    if buf.len() >= 14 && buf[0] == 0x42 && buf[1] == 0x4d {
        return "image/bmp";
    }
    if buf.len() < 12 {
        return "application/octet-stream";
    }
    if buf[0] == 0x89 && buf[1] == 0x50 && buf[2] == 0x4e && buf[3] == 0x47 {
        return "image/png";
    }
    if buf[0] == 0xff && buf[1] == 0xd8 {
        return "image/jpeg";
    }
    if buf[0] == 0x47 && buf[1] == 0x49 && buf[2] == 0x46 {
        return "image/gif";
    }
    if buf[0] == 0x52 && buf[1] == 0x49 && buf[2] == 0x46 && buf[3] == 0x46 && buf[8] == 0x57 && buf[9] == 0x45 && buf[10] == 0x42 && buf[11] == 0x50 {
        return "image/webp";
    }
    if buf[0] == 0x1a && buf[1] == 0x45 {
        return "video/webm";
    }
    if buf.len() >= 8 && buf[4] == 0x66 && buf[5] == 0x74 && buf[6] == 0x79 && buf[7] == 0x70 {
        return "video/mp4";
    }
    "application/octet-stream"
}

pub fn asset_ext_mime(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mp3" => Some("audio/mpeg"),
        "ogg" => Some("audio/ogg"),
        "wav" => Some("audio/wav"),
        _ => None,
    }
}

pub fn mime_from_ext(ext: &str, buffer: &[u8]) -> &'static str {
    asset_ext_mime(&normalize_inlay_ext(ext)).unwrap_or_else(|| detect_mime(buffer))
}

pub fn decode_data_uri(data_uri: &str) -> Option<(Vec<u8>, String)> {
    let rest = data_uri.strip_prefix("data:")?;
    let comma = rest.find(',')?;
    let meta = &rest[..comma];
    let payload = &rest[comma + 1..];
    let cleaned;
    let payload_slice = if payload.bytes().any(|b| b.is_ascii_whitespace()) {
        cleaned = payload.chars().filter(|c| !c.is_ascii_whitespace()).collect::<String>();
        cleaned.as_str()
    } else {
        payload
    };
    let buffer = base64::engine::general_purpose::STANDARD
        .decode(payload_slice)
        .ok()
        .or_else(|| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload_slice).ok())?;
    let mime = meta.split(';').next().filter(|s| !s.is_empty()).unwrap_or("application/octet-stream");
    Some((buffer, mime.to_string()))
}

pub fn encode_data_uri(buffer: &[u8], mime: &str) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(buffer)
    )
}

#[derive(serde::Serialize)]
pub struct InlaySidecar {
    pub ext: String,
    pub name: String,
    pub r#type: String,
    pub height: Option<f64>,
    pub width: Option<f64>,
}

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| !meta.file_type().is_symlink() && meta.is_file())
        .unwrap_or(false)
}

pub fn read_inlay_sidecar(dir: &Path, id: &str) -> Option<InlaySidecar> {
    let sidecar_path = inlay_sidecar_path(dir, id)?;
    if !is_regular_non_symlink(&sidecar_path) {
        return None;
    }
    let raw = std::fs::read(&sidecar_path).ok()?;
    let parsed: Value = serde_json::from_slice(&raw).ok()?;
    Some(InlaySidecar {
        ext: normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()).unwrap_or("")),
        name: parsed.get("name").and_then(|v| v.as_str()).unwrap_or(id).to_string(),
        r#type: parsed.get("type").and_then(|v| v.as_str()).unwrap_or("image").to_string(),
        height: parsed.get("height").and_then(|v| v.as_f64()),
        width: parsed.get("width").and_then(|v| v.as_f64()),
    })
}

pub struct InlayFile {
    pub buffer: Vec<u8>,
    pub ext: String,
    pub file_path: PathBuf,
    pub mtime_ms: u64,
    pub size: u64,
    pub mime: &'static str,
}

pub fn resolve_inlay_file_path(dir: &Path, id: &str) -> Option<PathBuf> {
    if !is_safe_inlay_id(id) {
        return None;
    }
    if let Some(sidecar) = read_inlay_sidecar(dir, id) {
        let candidate = inlay_file_path(dir, id, &sidecar.ext)?;
        if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
            if !meta.file_type().is_symlink() && meta.is_file() {
                return Some(candidate);
            }
        }
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let meta_name = format!("{id}.meta.json");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == meta_name {
            continue;
        }
        let Some((stem, _)) = name.rsplit_once('.') else { continue };
        if stem == id
            && entry
                .file_type()
                .map(|ft| !ft.is_symlink() && ft.is_file())
                .unwrap_or(false)
        {
            return Some(entry.path());
        }
    }
    None
}

pub fn read_inlay_file(dir: &Path, id: &str) -> Option<InlayFile> {
    let file_path = resolve_inlay_file_path(dir, id)?;
    let symlink_meta = std::fs::symlink_metadata(&file_path).ok()?;
    if symlink_meta.file_type().is_symlink() || !symlink_meta.is_file() {
        return None;
    }
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_string();
    let ext = normalize_inlay_ext(&ext);
    let mut file = std::fs::File::open(&file_path).ok()?;
    let stat = file.metadata().ok()?;
    let mut buffer = Vec::with_capacity(stat.len().min(64 * 1024 * 1024) as usize);
    file.read_to_end(&mut buffer).ok()?;
    let mtime_ms = stat
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some(InlayFile {
        mime: mime_from_ext(&ext, &buffer),
        buffer,
        ext,
        file_path,
        mtime_ms,
        size: stat.len(),
    })
}

pub fn write_inlay_sidecar(dir: &Path, id: &str, info: &Value) -> std::io::Result<()> {
    let Some(target_path) = inlay_sidecar_path(dir, id) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid inlay id"));
    };
    std::fs::create_dir_all(dir)?;
    let sidecar = serde_json::json!({
        "ext": normalize_inlay_ext(info.get("ext").and_then(|v| v.as_str()).unwrap_or("")),
        "name": info.get("name").and_then(|v| v.as_str()).unwrap_or(id),
        "type": info.get("type").and_then(|v| v.as_str()).unwrap_or("image"),
        "height": info.get("height"),
        "width": info.get("width"),
    });
    let tmp_path = dir.join(format!(".tmp-{id}-meta-{}-{:x}", now_ms(), rand::random::<u32>()));
    std::fs::write(&tmp_path, sidecar.to_string())?;
    if let Err(err) = std::fs::rename(&tmp_path, &target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn write_inlay_file(dir: &Path, id: &str, ext: &str, buffer: &[u8], info: Option<&Value>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let normalized_ext = normalize_inlay_ext(ext);
    let Some(target_path) = inlay_file_path(dir, id, &normalized_ext) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid inlay id"));
    };
    let tmp_path = dir.join(format!(".tmp-{id}-{}-{:x}", now_ms(), rand::random::<u32>()));
    let previous_path = resolve_inlay_file_path(dir, id);
    let prev_stat = previous_path.as_ref().and_then(|p| std::fs::metadata(p).ok());
    std::fs::write(&tmp_path, buffer)?;
    if let Err(err) = std::fs::rename(&tmp_path, &target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    let mut info = info.cloned().unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = info.as_object_mut() {
        obj.insert("ext".into(), Value::String(normalized_ext.clone()));
    }
    write_inlay_sidecar(dir, id, &info)?;
    let new_stat = std::fs::metadata(&target_path).ok();
    if let (Some(prev), Some(new)) = (prev_stat.as_ref(), new_stat.as_ref()) {
        let prev_version = inlay_source_version(prev.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default().as_millis() as u64, prev.len());
        let new_version = inlay_source_version(new.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default().as_millis() as u64, new.len());
        if prev_version != new_version {
            if let Some(thumb) = inlay_thumb_path(dir, id, &prev_version) {
                let _ = std::fs::remove_file(thumb);
            }
        }
    }
    if let Some(previous) = previous_path {
        if previous != target_path {
            let _ = std::fs::remove_file(previous);
        }
    }
    Ok(())
}

pub fn delete_inlay_raw_file(dir: &Path, id: &str) {
    let Some(file_path) = resolve_inlay_file_path(dir, id) else { return };
    if let Ok(meta) = std::fs::symlink_metadata(&file_path) {
        if meta.file_type().is_symlink() {
            return;
        }
    }
    if let Ok(stat) = std::fs::metadata(&file_path) {
        let version = inlay_source_version(
            stat.modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            stat.len(),
        );
        if let Some(thumb) = inlay_thumb_path(dir, id, &version) {
            let _ = std::fs::remove_file(thumb);
        }
    }
    let _ = std::fs::remove_file(file_path);
}

pub fn delete_inlay_file(dir: &Path, id: &str) {
    delete_inlay_raw_file(dir, id);
    if let Some(sidecar) = inlay_sidecar_path(dir, id) {
        let _ = std::fs::remove_file(sidecar);
    }
}

pub struct InlayListEntry {
    pub id: String,
    pub ext: String,
    pub file_path: PathBuf,
}

pub fn list_inlay_files(dir: &Path) -> Vec<InlayListEntry> {
    let _ = std::fs::create_dir_all(dir);
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == INLAY_MIGRATION_MARKER || name.ends_with(".meta.json") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else { continue };
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else { continue };
        if !metadata.is_file() {
            continue;
        }
        let dot_idx = name.rfind('.');
        let (id, raw_ext) = match dot_idx {
            Some(idx) => (name[..idx].to_string(), name[idx + 1..].to_string()),
            None => (name.clone(), String::new()),
        };
        let ext = normalize_inlay_ext(&raw_ext);
        if is_safe_inlay_id(&id) {
            entries.push(InlayListEntry { id, ext, file_path: entry.path() });
        }
    }
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries
}

pub fn read_inlay_legacy_info(db: &crate::db::Db, id: &str) -> Option<InlaySidecar> {
    let raw = db.kv_get(&format!("inlay_info/{id}"))?;
    let parsed: Value = serde_json::from_slice(&raw).ok()?;
    Some(InlaySidecar {
        ext: normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()).unwrap_or("")),
        name: parsed.get("name").and_then(|v| v.as_str()).unwrap_or(id).to_string(),
        r#type: parsed.get("type").and_then(|v| v.as_str()).unwrap_or("image").to_string(),
        height: parsed.get("height").and_then(|v| v.as_f64()),
        width: parsed.get("width").and_then(|v| v.as_f64()),
    })
}

pub fn read_inlay_info_payload(db: &crate::db::Db, dir: &Path, id: &str) -> Option<Vec<u8>> {
    if let Some(sidecar) = read_inlay_sidecar(dir, id) {
        return serde_json::to_vec(&sidecar).ok();
    }
    if let Some(legacy) = read_inlay_legacy_info(db, id) {
        return serde_json::to_vec(&legacy).ok();
    }
    db.kv_get(&format!("inlay_info/{id}"))
}

/// readInlayAssetPayload: sidecar + data uri (or raw signature text).
pub fn read_inlay_asset_payload(db: &crate::db::Db, dir: &Path, id: &str) -> Option<Vec<u8>> {
    let file = read_inlay_file(dir, id)?;
    let sidecar = read_inlay_sidecar(dir, id).or_else(|| read_inlay_legacy_info(db, id));
    let ext = sidecar.as_ref().map(|s| s.ext.clone()).unwrap_or(file.ext.clone());
    let name = sidecar.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| id.to_string());
    let r#type = sidecar.as_ref().map(|s| s.r#type.clone()).unwrap_or_else(|| "image".into());
    let data = if r#type == "signature" {
        Value::String(String::from_utf8_lossy(&file.buffer).into_owned())
    } else {
        Value::String(encode_data_uri(&file.buffer, file.mime))
    };
    serde_json::to_vec(&serde_json::json!({
        "ext": ext,
        "name": name,
        "type": r#type,
        "height": sidecar.as_ref().and_then(|s| s.height),
        "width": sidecar.as_ref().and_then(|s| s.width),
        "data": data,
    }))
    .ok()
}

/// migrateInlaysToFilesystem: kv `inlay/*` rows move into the active inlay directory.
pub fn migrate_inlays_to_filesystem(db: &crate::db::Db, dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let marker = dir.join(INLAY_MIGRATION_MARKER);
    if marker.exists() {
        return;
    }
    let keys = db.kv_list("inlay/").unwrap_or_default();
    let mut any_write_err = false;
    for key in keys {
        let Some(id) = key.strip_prefix("inlay/").map(str::to_string) else {
            continue;
        };
        if !is_safe_inlay_id(&id) {
            continue;
        }
        if resolve_inlay_file_path(dir, &id).is_some() {
            let _ = db.kv_del(&key);
            let _ = db.kv_del(&format!("inlay_thumb/{id}"));
            let _ = db.kv_del(&format!("inlay_info/{id}"));
            continue;
        }
        let Some(value) = db.kv_get(&key) else { continue };
        let Ok(parsed) = serde_json::from_slice::<Value>(&value) else { continue };
        let r#type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("image").to_string();
        let ext = normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()).unwrap_or(""));
        let buffer = if r#type == "signature" {
            parsed.get("data").and_then(|v| v.as_str()).unwrap_or("").as_bytes().to_vec()
        } else {
            match parsed.get("data").and_then(|v| v.as_str()).and_then(decode_data_uri) {
                Some((buffer, _)) => buffer,
                None => continue,
            }
        };
        let info = read_inlay_legacy_info(db, &id).unwrap_or_else(|| InlaySidecar {
            ext: ext.clone(),
            name: parsed.get("name").and_then(|v| v.as_str()).unwrap_or(&id).to_string(),
            r#type: r#type.clone(),
            height: parsed.get("height").and_then(|v| v.as_f64()),
            width: parsed.get("width").and_then(|v| v.as_f64()),
        });
        let info_json = serde_json::to_value(&info).unwrap();
        if write_inlay_file(dir, &id, &ext, &buffer, Some(&info_json)).is_err() {
            any_write_err = true;
            continue;
        }
        let _ = db.kv_del(&key);
        let _ = db.kv_del(&format!("inlay_thumb/{id}"));
        let _ = db.kv_del(&format!("inlay_info/{id}"));
    }
    if !any_write_err {
        let _ = std::fs::write(marker, format_local_rfc3339(&jiff::Zoned::now()));
    }
}

fn format_local_rfc3339(now: &jiff::Zoned) -> String {
    now.timestamp().display_with_offset(now.offset()).to_string()
}

fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// Cross-drive safe migration of inlay assets and `.meta.json` sidecars from
/// `from_dir` to `to_dir`. Skips hidden files and symlinks; verifies SHA-256
/// equality before skipping an existing file of the same size; copies via a
/// temporary file + atomic rename. Callers remove source files only AFTER the
/// new directory config is persisted.
pub fn copy_inlay_directory(from_dir: &Path, to_dir: &Path) -> std::io::Result<(usize, usize, Vec<PathBuf>)> {
    std::fs::create_dir_all(to_dir)?;
    if !from_dir.exists() {
        return Ok((0, 0, Vec::new()));
    }
    let mut files_to_move: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for entry in std::fs::read_dir(from_dir)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(Some((_canon, _))) = crate::path_guard::resolve_existing_regular_file_in_dir(from_dir, &name) else {
            continue;
        };
        let src_path = entry.path();
        let dst_path = to_dir.join(&name);
        if let Ok(dst_meta) = std::fs::symlink_metadata(&dst_path) {
            if dst_meta.file_type().is_symlink() {
                continue;
            }
        }
        let skip = match std::fs::symlink_metadata(&dst_path) {
            Ok(dst_meta) if dst_meta.is_file() && !dst_meta.file_type().is_symlink() && dst_meta.len() == meta.len() => {
                sha256_file(&src_path)? == sha256_file(&dst_path)?
            }
            _ => false,
        };
        files_to_move.push((src_path, dst_path, skip));
    }

    let mut migrated = 0usize;
    let mut skipped = 0usize;
    let mut sources = Vec::with_capacity(files_to_move.len());
    for (src_path, dst_path, skip) in files_to_move {
        if skip {
            skipped += 1;
            sources.push(src_path);
            continue;
        }
        let tmp_dst = to_dir.join(format!(".tmp-migrate-{}-{:x}", now_ms(), rand::random::<u32>()));
        if let Err(err) = std::fs::copy(&src_path, &tmp_dst).and_then(|_| std::fs::rename(&tmp_dst, &dst_path)) {
            let _ = std::fs::remove_file(&tmp_dst);
            return Err(err);
        }
        migrated += 1;
        sources.push(src_path);
    }
    Ok((migrated, skipped, sources))
}

pub fn cleanup_migrated_inlay_source(from_dir: &Path, sources: &[PathBuf]) {
    for src in sources {
        let Ok(meta) = std::fs::symlink_metadata(src) else { continue };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if !crate::path_guard::is_path_inside_dir(from_dir, src, false, true) {
            continue;
        }
        let _ = std::fs::remove_file(src);
    }
    let td = thumb_dir(from_dir);
    if let Ok(meta) = std::fs::symlink_metadata(&td) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let _ = std::fs::remove_dir_all(&td);
        }
    }
}

/// Remove inlay assets, sidecars, `.thumbs/`, and `.migrated_to_fs` inside
/// `dir` without removing `dir` itself (safe when `dir` is a mountpoint).
pub fn clear_inlay_directory_contents(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == THUMB_DIR_NAME {
            if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    let _ = std::fs::remove_dir_all(entry.path());
                } else if meta.file_type().is_symlink() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            continue;
        }
        if name == INLAY_MIGRATION_MARKER {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
            if meta.is_file() || meta.file_type().is_symlink() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

pub fn directory_inlay_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    for entry in list_inlay_files(dir) {
        if let Ok(st) = std::fs::metadata(&entry.file_path) {
            total = total.saturating_add(st.len());
        }
        if let Some(sidecar) = inlay_sidecar_path(dir, &entry.id) {
            if let Ok(st) = std::fs::metadata(&sidecar) {
                total = total.saturating_add(st.len());
            }
        }
    }
    total
}

/// Encode a `DynamicImage` to lossy WebP at `quality` (1..=100), falling back
/// to lossless WebP if VP8 bounds are exceeded.
pub fn encode_lossy_webp(image: &image::DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let q = (quality as f32).clamp(1.0, 100.0);
    let encoder = webp_lossy::Encoder::new(webp_lossy::Config::new(q));
    let lossy = if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        encoder.encode_rgba(rgba.width(), rgba.height(), rgba.as_raw())
    } else {
        let rgb = image.to_rgb8();
        encoder.encode_rgb(rgb.width(), rgb.height(), rgb.as_raw())
    };
    if let Ok(bytes) = lossy {
        return Some(bytes);
    }
    use image::ImageEncoder;
    let rgba = image.to_rgba8();
    let mut cursor = std::io::Cursor::new(Vec::new());
    let enc = image::codecs::webp::WebPEncoder::new_lossless(&mut cursor);
    enc.write_image(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
        image::ExtendedColorType::Rgba8,
    )
    .ok()?;
    Some(cursor.into_inner())
}

/// Decode an image with strict dimension and memory ceilings so crafted
/// pixel-bomb payloads cannot exhaust server RAM.
pub fn decode_bounded_image(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().ok()
}

/// Lazy lossy webp thumbnail (Q=75, max 320px side), cached atomically by source
/// version in `<inlay_dir>/.thumbs/`.
pub fn ensure_inlay_thumb(dir: &Path, id: &str, width: u32) -> Option<(Vec<u8>, String)> {
    let file_path = resolve_inlay_file_path(dir, id)?;
    let stat = std::fs::metadata(&file_path).ok()?;
    let mtime_ms = stat
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let version = inlay_source_version(mtime_ms, stat.len());
    let thumb_path = inlay_thumb_path(dir, id, &version)?;
    if is_regular_non_symlink(&thumb_path) {
        if let Ok(buffer) = std::fs::read(&thumb_path) {
            return Some((buffer, version));
        }
    } else if thumb_path.symlink_metadata().is_ok() {
        // Symlinked (or otherwise non-regular) cache file: reject, never follow.
        return None;
    }
    let raw_ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let ext = normalize_inlay_ext(raw_ext);
    if let Some(ext_mime) = asset_ext_mime(&ext) {
        if !matches!(
            ext_mime,
            "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "image/bmp"
        ) {
            return None;
        }
    }
    let source_bytes = std::fs::read(&file_path).ok()?;
    let mime = mime_from_ext(&ext, &source_bytes);
    if !matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "image/bmp"
    ) {
        return None;
    }
    let image = decode_bounded_image(&source_bytes)?;
    let target_side = width.clamp(16, 2048);
    let thumb = if image.width() > target_side || image.height() > target_side {
        image.thumbnail(target_side, target_side)
    } else {
        image
    };
    let buffer = encode_lossy_webp(&thumb, 75)?;
    if buffer.is_empty() {
        return None;
    }
    let tdir = thumb_dir(dir);
    let _ = std::fs::create_dir_all(&tdir);
    let tmp_path = tdir.join(format!(".tmp-{id}-{}-{:x}", now_ms(), rand::random::<u32>()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&tmp_path) {
        use std::io::Write;
        if f.write_all(&buffer).is_ok() {
            drop(f);
            if std::fs::rename(&tmp_path, &thumb_path).is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        } else {
            drop(f);
            let _ = std::fs::remove_file(&tmp_path);
        }
    }
    Some((buffer, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_exts() {
        assert!(is_safe_inlay_id("abc-1_2"));
        assert!(!is_safe_inlay_id(".x"));
        assert!(!is_safe_inlay_id("a..b"));
        assert_eq!(normalize_inlay_ext(" JP2 "), "jp2");
        assert_eq!(normalize_inlay_ext(""), "bin");
    }

    #[test]
    fn data_uri_roundtrip() {
        let uri = encode_data_uri(b"hello", "image/png");
        let (buf, mime) = decode_data_uri(&uri).unwrap();
        assert_eq!(buf, b"hello");
        assert_eq!(mime, "image/png");
    }

    #[test]
    fn write_read_delete_and_migrate_directory() {
        let dir = std::env::temp_dir().join(format!("prust-inlay-{}", uuid::Uuid::new_v4()));
        let dst = std::env::temp_dir().join(format!("prust-inlay-dst-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_inlay_file(&dir, "pic", "png", b"bytes", None).unwrap();
        let file = read_inlay_file(&dir, "pic").unwrap();
        assert_eq!(file.buffer, b"bytes");
        assert_eq!(file.ext, "png");
        assert_eq!(file.mime, "image/png");
        assert!(read_inlay_sidecar(&dir, "pic").unwrap().name == "pic");
        assert!(!is_safe_inlay_id("con"));
        assert!(!is_safe_inlay_id("a<b"));
        let wrapped = "data:image/png;base64,\n aGVs\r\nbG8=";
        assert_eq!(decode_data_uri(wrapped).unwrap().0, b"hello");
        // foo.bar.png must not resolve for id "foo"
        write_inlay_file(&dir, "foo.bar", "png", b"other", None).unwrap();
        assert!(resolve_inlay_file_path(&dir, "foo").is_none());

        // Same-size different content must NOT be skipped during migration (SHA-256 check).
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("pic.png"), b"OTHER").unwrap();
        let (migrated, skipped, sources) = copy_inlay_directory(&dir, &dst).unwrap();
        assert_eq!(migrated, 4); // pic.png (overwritten), pic.meta.json, foo.bar.png, foo.bar.meta.json
        assert_eq!(skipped, 0);
        assert_eq!(read_inlay_file(&dst, "pic").unwrap().buffer, b"bytes");
        cleanup_migrated_inlay_source(&dir, &sources);
        assert!(read_inlay_file(&dir, "pic").is_none());

        clear_inlay_directory_contents(&dst);
        assert!(dst.exists());
        assert!(read_inlay_file(&dst, "pic").is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dst);
    }
    #[test]
    fn format_local_rfc3339_preserves_offset_without_zone_suffix() {
        let ts: jiff::Timestamp = "2026-12-19T11:38:11.123456Z".parse().unwrap();

        let kst = ts.to_zoned(jiff::tz::TimeZone::fixed(jiff::tz::offset(9)));
        assert_eq!(format_local_rfc3339(&kst), "2026-12-19T20:38:11.123456+09:00");

        let utc = ts.to_zoned(jiff::tz::TimeZone::UTC);
        assert_eq!(format_local_rfc3339(&utc), "2026-12-19T11:38:11.123456+00:00");

        let est = ts.to_zoned(jiff::tz::TimeZone::fixed(jiff::tz::offset(-5)));
        assert_eq!(format_local_rfc3339(&est), "2026-12-19T06:38:11.123456-05:00");

        let live = format_local_rfc3339(&jiff::Zoned::now());
        let re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?[+-]\d{2}:\d{2}$").unwrap();
        assert!(re.is_match(&live), "unexpected RFC 3339 timestamp format: {live}");
        assert!(live.parse::<jiff::Timestamp>().is_ok(), "failed to parse RFC 3339 timestamp: {live}");
    }
}