//! Inlay assets on the filesystem (server.cjs inlay section): id/ext
//! validation, sidecar metadata `.meta.json`, versioned webp thumbs, data-URI
//! payloads and kv→fs migration.

use crate::state::now_ms;
use base64::Engine;
use serde_json::Value;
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
    !id.is_empty()
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && !id.contains(':')
        && !id.contains('\0')
        && !id.contains('/')
        && !id.contains('\\')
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
    let buffer = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()
        .or_else(|| base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload).ok())?;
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

pub fn read_inlay_sidecar(save_dir: &Path, id: &str) -> Option<InlaySidecar> {
    let raw = std::fs::read(inlay_sidecar_path(save_dir, id)?).ok()?;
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
        if candidate.exists() {
            if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                if !meta.file_type().is_symlink() && meta.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let prefix = format!("{id}.");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) && name != format!("{id}.meta.json") {
            if let Ok(meta) = entry.file_type() {
                if !meta.is_symlink() && meta.is_file() {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}

pub fn read_inlay_file(save_dir: &Path, id: &str) -> Option<InlayFile> {
    let file_path = resolve_inlay_file_path(save_dir, id)?;
    // Reject symlinks at the resolved file path
    let symlink_meta = std::fs::symlink_metadata(&file_path).ok()?;
    if symlink_meta.file_type().is_symlink() {
        return None;
    }
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_string();
    let ext = normalize_inlay_ext(&ext);
    let buffer = std::fs::read(&file_path).ok()?;
    let stat = std::fs::metadata(&file_path).ok()?;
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

pub fn write_inlay_sidecar(save_dir: &Path, id: &str, info: &Value) -> std::io::Result<()> {
    let sidecar = serde_json::json!({
        "ext": normalize_inlay_ext(info.get("ext").and_then(|v| v.as_str()).unwrap_or("")),
        "name": info.get("name").and_then(|v| v.as_str()).unwrap_or(id),
        "type": info.get("type").and_then(|v| v.as_str()).unwrap_or("image"),
        "height": info.get("height"),
        "width": info.get("width"),
    });
    std::fs::write(inlay_sidecar_path(save_dir, id).unwrap(), sidecar.to_string())
}

pub fn write_inlay_file(dir: &Path, id: &str, ext: &str, buffer: &[u8], info: Option<&Value>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let normalized_ext = normalize_inlay_ext(ext);
    let target_path = inlay_file_path(dir, id, &normalized_ext).unwrap();
    let tmp_path = dir.join(format!(".tmp-{id}-{}-{:x}", now_ms(), rand::random::<u32>()));
    let previous_path = resolve_inlay_file_path(dir, id);
    let prev_stat = previous_path.as_ref().and_then(|p| std::fs::metadata(p).ok());
    std::fs::write(&tmp_path, buffer)?;
    if let Err(err) = std::fs::rename(&tmp_path, &target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    let info = info.cloned().unwrap_or_else(|| serde_json::json!({}));
    write_inlay_sidecar(dir, id, &info)?;
    let new_stat = std::fs::metadata(&target_path).ok();
    if let (Some(prev), Some(new)) = (prev_stat.as_ref(), new_stat.as_ref()) {
        let prev_version = inlay_source_version(prev.modified().ok().map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64).unwrap_or(0), prev.len());
        let new_version = inlay_source_version(new.modified().ok().map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64).unwrap_or(0), new.len());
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

pub fn delete_inlay_raw_file(save_dir: &Path, id: &str) {
    let Some(file_path) = resolve_inlay_file_path(save_dir, id) else { return };
    // Reject symlinks
    if let Ok(meta) = std::fs::symlink_metadata(&file_path) {
        if meta.file_type().is_symlink() {
            return;
        }
    }
    if let Ok(stat) = std::fs::metadata(&file_path) {
        let version = inlay_source_version(
            stat.modified().ok().map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64).unwrap_or(0),
            stat.len(),
        );
        if let Some(thumb) = inlay_thumb_path(save_dir, id, &version) {
            let _ = std::fs::remove_file(thumb);
        }
    }
    let _ = std::fs::remove_file(file_path);
}

pub fn delete_inlay_file(save_dir: &Path, id: &str) {
    delete_inlay_raw_file(save_dir, id);
    if let Some(sidecar) = inlay_sidecar_path(save_dir, id) {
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

pub fn read_inlay_info_payload(db: &crate::db::Db, save_dir: &Path, id: &str) -> Option<Vec<u8>> {
    if let Some(sidecar) = read_inlay_sidecar(save_dir, id) {
        return serde_json::to_vec(&sidecar).ok();
    }
    if let Some(legacy) = read_inlay_legacy_info(db, id) {
        return serde_json::to_vec(&legacy).ok();
    }
    db.kv_get(&format!("inlay_info/{id}"))
}

/// readInlayAssetPayload: sidecar + data uri (or raw signature text).
pub fn read_inlay_asset_payload(db: &crate::db::Db, save_dir: &Path, id: &str) -> Option<Vec<u8>> {
    let file = read_inlay_file(save_dir, id)?;
    let sidecar = read_inlay_sidecar(save_dir, id).or_else(|| read_inlay_legacy_info(db, id));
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

/// migrateInlaysToFilesystem: kv `inlay/*` rows move into inlay directory files.
pub fn migrate_inlays_to_filesystem(db: &crate::db::Db, dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
    let marker = dir.join(INLAY_MIGRATION_MARKER);
    if marker.exists() {
        return;
    }
    let keys = db.kv_list("inlay/").unwrap_or_default();
    for key in keys {
        let id = key.trim_start_matches("inlay/").to_string();
        if !is_safe_inlay_id(&id) {
            continue;
        }
        if read_inlay_file(dir, &id).is_some() {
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
        let _ = write_inlay_file(dir, &id, &ext, &buffer, Some(&info_json));
        let _ = db.kv_del(&key);
        let _ = db.kv_del(&format!("inlay_thumb/{id}"));
        let _ = db.kv_del(&format!("inlay_info/{id}"));
    }
    let _ = std::fs::write(marker, chrono::Local::now().to_rfc3339());
}

/// Cross-drive safe migration of inlay assets and `.meta.json` sidecars from
/// `from_dir` to `to_dir`. Returns `(migrated_count, skipped_count, source_files)`
/// so callers only delete source files after the config switch is persisted.
///
/// Symlinks and non-regular files are skipped. Destination symlinks are rejected.
pub fn copy_inlay_directory(from_dir: &Path, to_dir: &Path) -> std::io::Result<(usize, usize, Vec<PathBuf>)> {
    std::fs::create_dir_all(to_dir)?;
    if !from_dir.exists() {
        return Ok((0, 0, Vec::new()));
    }
    let mut files_to_move: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for entry in std::fs::read_dir(from_dir)? {
        let entry = entry?;
        let meta = entry.file_type()?;
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let src_path = entry.path();
        // Validate source is a non-symlink regular file inside from_dir
        let resolved = match crate::path_guard::resolve_existing_regular_file_in_dir(from_dir, &name) {
            Ok(r) => r,
            Err(_) => continue, // invalid or symlinked name — skip
        };
        match resolved {
            Some((_canon, _src_meta)) => {}
            None => continue, // vanished
        }
        let src_meta = std::fs::symlink_metadata(&src_path)?;
        let dst_path = to_dir.join(&name);
        // Reject destination symlinks
        if let Ok(dst_meta) = std::fs::symlink_metadata(&dst_path) {
            if dst_meta.file_type().is_symlink() {
                continue; // skip symlinked destination
            }
        }
        let skip = dst_path
            .symlink_metadata()
            .map(|m| m.is_file() && m.len() == src_meta.len())
            .unwrap_or(false);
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
        // Verify each source is a non-symlink regular file strictly inside from_dir
        let Ok(meta) = std::fs::symlink_metadata(src) else { continue };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        if !crate::path_guard::is_path_inside_dir(from_dir, src, false, true) {
            continue;
        }
        let _ = std::fs::remove_file(src);
    }
    // Verify .thumbs dir is a real directory (not a symlink) before removing
    let td = thumb_dir(from_dir);
    if let Ok(meta) = std::fs::symlink_metadata(&td) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let _ = std::fs::remove_dir_all(&td);
        }
    }
}

/// Lazy webp thumbnail, cached by source version (inlay/.thumbs).
pub fn ensure_inlay_thumb(save_dir: &Path, id: &str, width: u32) -> Option<(Vec<u8>, String)> {
    let file = read_inlay_file(save_dir, id)?;
    let version = inlay_source_version(file.mtime_ms, file.size);
    let thumb_path = inlay_thumb_path(save_dir, id, &version)?;
    if thumb_path.exists() {
        if let Ok(buffer) = std::fs::read(&thumb_path) {
            return Some((buffer, version));
        }
    }
    if !matches!(file.mime, "image/png" | "image/jpeg" | "image/webp" | "image/gif") {
        return None;
    }
    let image = image::load_from_memory(&file.buffer).ok()?;
    let target_width = width.clamp(16, 2048);
    let thumb = if image.width() > target_width {
        let height = (image.height() as f64 * target_width as f64 / image.width() as f64).round() as u32;
        image.thumbnail(target_width, height.max(1))
    } else {
        image
    };
    let rgba = thumb.to_rgba8();
    let _ = std::fs::create_dir_all(thumb_dir(save_dir));
    use image::ImageEncoder;
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let enc = image::codecs::webp::WebPEncoder::new_lossless(&mut cursor);
        enc.write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    }
    let buffer = cursor.into_inner();
    if buffer.is_empty() {
        return None;
    }
    // Atomic write: write to a unique temp file then rename
    let tmp_path = std::path::Path::new(&thumb_path).with_file_name(
        format!(".{}.{}.tmp", id, uuid::Uuid::new_v4()),
    );
    if std::fs::write(&tmp_path, &buffer).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return Some((buffer, version));
    }
    if std::fs::rename(&tmp_path, &thumb_path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return Some((buffer, version));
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
        assert_eq!(read_inlay_sidecar(&dir, "pic").unwrap().name, "pic");

        let (migrated, skipped, sources) = copy_inlay_directory(&dir, &dst).unwrap();
        assert_eq!(migrated, 2); // pic.png + pic.meta.json
        assert_eq!(skipped, 0);
        cleanup_migrated_inlay_source(&dir, &sources);
        assert!(read_inlay_file(&dir, "pic").is_none());
        assert_eq!(read_inlay_file(&dst, "pic").unwrap().buffer, b"bytes");

        delete_inlay_file(&dst, "pic");
        assert!(read_inlay_file(&dst, "pic").is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn copy_inlay_directory_skips_symlinks() {
        let dir = std::env::temp_dir().join(format!("prust-inlay-sym-{}", uuid::Uuid::new_v4()));
        let dst = std::env::temp_dir().join(format!("prust-inlay-sym-dst-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!("prust-inlay-sym-out-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        write_inlay_file(&dir, "ok", "png", b"ok-bytes", None).unwrap();

        // Create a symlink inside dir pointing to an outside file
        let outside_file = outside.join("evil.png");
        std::fs::write(&outside_file, b"leaked").unwrap();
        let link = dir.join("evil.png");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, &link).unwrap();
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(&outside_file, &link).is_err() {
                // Symlinks may need admin; skip the symlink-specific assertions
                let _ = std::fs::remove_dir_all(&dir);
                let _ = std::fs::remove_dir_all(&dst);
                let _ = std::fs::remove_dir_all(&outside);
                return;
            }
        }

        let (migrated, skipped, sources) = copy_inlay_directory(&dir, &dst).unwrap();
        // ok.png + ok.meta.json migrated, evil.png symlink skipped
        assert_eq!(migrated, 2);
        assert_eq!(skipped, 0);
        assert!(read_inlay_file(&dst, "ok").is_some());
        // evil.png should not exist in dst (symlink was skipped)
        assert!(read_inlay_file(&dst, "evil").is_none());

        cleanup_migrated_inlay_source(&dir, &sources);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dst);
        let _ = std::fs::remove_dir_all(&outside);
    }
}