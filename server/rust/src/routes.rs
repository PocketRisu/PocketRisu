//! Route wiring (server.cjs): every `/api/*` endpoint, the proxy family,
//! WS upgrades, static dist serving with node-mode injection, and the
//! shared db cache / persist plumbing.

use crate::archive::{
    add_inlay_ref_counts, archive_key, archive_meta_key, archived_stubs_of,
    build_uncleanable_set, decode_archive_payload, find_archive_conflicts,
    inline_archived_characters, is_archivable_cha_id,
    list_archive_metas, list_archive_payload_keys_for, list_orphan_archive_rows,
    purge_orphan_archive_rows, read_archive_meta, restore_unmerged_archived_chats, write_archive_row,
    add_archived_character_refs, add_live_manifest_refs, collect_plugin_storage_asset_refs,
    stats_basename, ArchiveWriteResult, ARCHIVE_META_PREFIX,
    INLAY_REFS_VERSION,
};
use crate::auth::{self, CheckActiveSessionOpts};
use crate::backups::{
    self, check_disk_space, decode_database_with_persistent_chat_ids,
    ensure_chat_store, export_backup_route, import_route, invalidate_db_cache,
    prepare_import_route, settings_estimate_route,
};
use crate::cold_storage::restore_cold_storage_chat;
use crate::hash::{
    calculate_hash, database_hash_diagnostics, message_fingerprint,
    normalize_json, prefix_fingerprint,
};
use crate::httpx;
use crate::inlay;
use crate::jsonpatch::apply_patch;
use crate::logs::{self, LogFilter};
use crate::manifests::{self, Activate, Descriptor};
use crate::model_jobs;
use crate::msgpack;
use crate::patch::clone_patch_snapshot;
use crate::path_guard;
use crate::plugin_storage::{PluginKvOp, PluginStorage};
use crate::risu_account;
use crate::risu_save::{
    decode_risu_save, encode_risu_save_legacy, md5_hex, sha256_hex,
};
use crate::state::{now_ms, AppState, SESSION_LIFETIME_MS};
use axum::{
    body::Body,
    extract::{Path, RawQuery, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing, Json, Router,
};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::ffi::OsStr;
use std::sync::Arc;

pub const DEFAULT_PORT: u16 = 16177;

pub struct Config {
    pub port: u16,
    pub host: Option<std::net::IpAddr>,
    pub bind: Option<std::net::SocketAddr>,
    pub dist: Option<PathBuf>,
    pub save: PathBuf,
    /// Opt-in for binding a non-loopback address (LAN / Docker self-hosting).
    pub allow_non_loopback: bool,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub no_tls: bool,
}

/// `POCKETRISU_ALLOW_NON_LOOPBACK=1|true` enables broad binds without the flag.
fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref().map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1") | Some("true")
    )
}

impl Config {
    pub fn parse_args<It, S>(args: It) -> Result<Option<Config>, String>
    where
        It: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut port = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
        let mut host: Option<std::net::IpAddr> = None;
        let mut bind: Option<std::net::SocketAddr> = None;
        let mut dist: Option<PathBuf> = None;
        let mut save = PathBuf::from("save");
        let mut allow_non_loopback = env_flag("POCKETRISU_ALLOW_NON_LOOPBACK");
        let mut tls_cert: Option<PathBuf> = None;
        let mut tls_key: Option<PathBuf> = None;
        let mut no_tls = false;
        let args: Vec<String> = args.into_iter().map(|a| a.as_ref().to_string()).collect();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--dist" => { i += 1; if i < args.len() { dist = Some(PathBuf::from(&args[i])); } }
                "--port" => { i += 1; if i < args.len() { port = args[i].parse().unwrap_or(port); } }
                "--save" => { i += 1; if i < args.len() { save = PathBuf::from(&args[i]); } }
                "--host" => {
                    i += 1;
                    if i < args.len() {
                        host = Some(args[i].parse().map_err(|_| format!("invalid host: {}", args[i]))?);
                    }
                }
                "--bind" => {
                    i += 1;
                    if i < args.len() {
                        bind = Some(args[i].parse().map_err(|_| format!("invalid bind: {}", args[i]))?);
                    }
                }
                "--allow-non-loopback" => allow_non_loopback = true,
                "--tls-cert" => { i += 1; if i < args.len() { tls_cert = Some(PathBuf::from(&args[i])); } }
                "--tls-key" => { i += 1; if i < args.len() { tls_key = Some(PathBuf::from(&args[i])); } }
                "--no-tls" => no_tls = true,
                "--help" | "-h" => {
                    usage_text();
                    return Ok(None);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
            i += 1;
        }
        if let Some(addr) = bind { port = addr.port(); }
        // HOST env applies only when the CLI did not pick an address; an
        // unparseable HOST (shells set it to a hostname) is ignored, like PORT.
        if host.is_none() && bind.is_none() {
            host = std::env::var("HOST").ok().and_then(|h| h.trim().parse().ok());
        }
        // Broad binds stay opt-in regardless of flag order.
        let opt_in = if allow_non_loopback { "" } else { " (pass --allow-non-loopback or set POCKETRISU_ALLOW_NON_LOOPBACK=1 to override)" };
        if let Some(ip) = host {
            if !ip.is_loopback() && !allow_non_loopback {
                return Err(format!("host must be loopback, got {ip}{opt_in}"));
            }
        }
        if let Some(addr) = bind {
            if !addr.ip().is_loopback() && !allow_non_loopback {
                return Err(format!("bind must be loopback, got {addr}{opt_in}"));
            }
        }
        if tls_cert.is_some() != tls_key.is_some() {
            return Err("--tls-cert and --tls-key must be given together".into());
        }
        Ok(Some(Config { port, host, bind, dist, save, allow_non_loopback, tls_cert, tls_key, no_tls }))
    }

    pub fn bind_addr(&self) -> std::net::SocketAddr {
        self.bind.unwrap_or_else(|| {
            std::net::SocketAddr::new(self.host.unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)), self.port)
        })
    }
}

pub fn usage_text() {
    eprintln!("usage: pocketrisu-server [--dist DIR] [--port N] [--host IP] [--bind IP:PORT] [--save DIR] [--allow-non-loopback] [--tls-cert FILE --tls-key FILE] [--no-tls]");
}
pub const DB_BLOB_KEY: &str = "database/database.bin";
pub const DB_BACKUP_PREFIX: &str = "database/dbbackup-";
const BOOT_REMINDER_KEY: &str = "config/boot-backup-reminder";
const BACKUP_PATH_CONFIG_KEY: &str = "config/server-backup-path";
const INLAY_PATH_CONFIG_KEY: &str = "config/inlay-dir-path";
const INLAY_PATH_MARKER_FILE: &str = "__inlay_path";
const SNAPSHOT_LIMIT_COUNT_KEY: &str = "config/snapshot-max-count";
const SNAPSHOT_LIMIT_BYTES_KEY: &str = "config/snapshot-max-bytes";
const SNAPSHOT_LIMIT_DEFAULT_COUNT: i64 = 20;
const SNAPSHOT_LIMIT_DEFAULT_BYTES: i64 = 500 * 1024 * 1024;
const SNAPSHOT_LIMIT_MIN_COUNT: i64 = 1;
const SNAPSHOT_LIMIT_MAX_COUNT: i64 = 100;
const SNAPSHOT_LIMIT_MIN_BYTES: i64 = 10 * 1024 * 1024;
const SNAPSHOT_LIMIT_MAX_BYTES: i64 = 50 * 1024 * 1024 * 1024;
const REMOTE_MIGRATION_MARKER_KEY: &str = "migration/disable-remote-saving";
const PLUGIN_STORAGE_POINTER: &str = "/pluginCustomStorage";
const CHAT_FIELD_PATH_RE: &str = "^/characters/\\d+/chats/\\d+/([^/]+)";
const ALLOWED_CHAT_OP_TYPES: &[&str] = &["add", "replace", "remove"];
const BULK_READ_MAX_KEYS: usize = 2000;
const BULK_BATCH: usize = 50;
const BULK_READ_MAX_BYTES: usize = 256 * 1024 * 1024;
// server.cjs BULK_WRITE_RESERVED_PREFIXES (also enforced on non-DB /api/patch).
const BULK_WRITE_RESERVED_PREFIXES: &[&str] = &[
    "inlay/",
    "inlay_info/",
    "inlay_thumb/",
    "inlay_meta/",
    "config/",
    "__import_stage/",
    "plugin-storage-snapshot/",
    "plugin-storage-blob/",
    "plugin-storage/",
    "database/",
    "archive/",
    "archive-meta/",
    "migration/",
    "migration-backup/",
];
const MIGRATE_RESERVED_PREFIXES: &[&str] = &["config/", "plugin-storage-snapshot/", "plugin-storage-blob/", "__import_stage/"];
/// Keys no generic /api/write or /api/remove may touch (server.cjs 400s).
fn is_internal_reserved_key(key: &str) -> bool {
    key.starts_with("config/") || key.starts_with("__import_stage/")
}
fn is_bulk_reserved_key(key: &str) -> bool {
    BULK_WRITE_RESERVED_PREFIXES.iter().any(|p| key.starts_with(p))
}
const AUTO_SWEEP_GRACE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const ARCHIVE_BATCH_MAX: usize = 100;
const BACKUP_FILENAME_RE: &str = "^risu-backup-\\d+\\.bin$";
const COMPRESS_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp"];

fn hex_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new("^(?:[0-9a-fA-F]{2})+$").unwrap())
}

fn backup_filename_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(BACKUP_FILENAME_RE).unwrap())
}

fn is_backup_filename(name: &str) -> bool {
    backup_filename_re().is_match(name)
}

// ── Glue helpers ─────────────────────────────────────────────────────────────

fn read_body_limit_resp() -> Response {
    payload_too_large_response()
}

async fn read_body_limited(headers: &HeaderMap, body: Body, limit: usize) -> Result<Vec<u8>, Response> {
    use http_body_util::BodyExt;
    let limit_u64 = limit as u64;
    let drain_ceiling = (3u64.saturating_mul(limit_u64)).max(1024 * 1024);
    let mut parsed_content_length: Option<u64> = None;
    for value in headers.get_all(header::CONTENT_LENGTH) {
        let Ok(raw) = value.to_str() else {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid Content-Length header"));
        };
        let Ok(len) = raw.trim().parse::<u64>() else {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid Content-Length header"));
        };
        if let Some(prev) = parsed_content_length {
            if prev != len {
                return Err(err_json(StatusCode::BAD_REQUEST, "Conflicting Content-Length headers"));
            }
        }
        parsed_content_length = Some(len);
    }
    if let Some(len) = parsed_content_length {
        if len > limit_u64 {
            drain_bounded(body, drain_ceiling).await;
            return Err(read_body_limit_resp());
        }
    }
    let mut body = body;
    let mut buf: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return Err(err_json(StatusCode::BAD_REQUEST, "Failed to read request body"));
        };
        if let Some(data) = frame.data_ref() {
            if (buf.len() as u64).saturating_add(data.len() as u64) > limit_u64 {
                drain_bounded(body, drain_ceiling).await;
                return Err(read_body_limit_resp());
            }
            buf.extend_from_slice(data);
        }
    }
    Ok(buf)
}

/// POST bodies without content-type (fetch defaults) still parse as JSON.
async fn lenient_json(headers: &HeaderMap, raw: Body) -> Result<Value, Response> {
    let bytes = read_body_limited(headers, raw, httpx::JSON_LIMIT).await?;
    if bytes.is_empty() { return Ok(json!({})); }
    Ok(serde_json::from_slice(&bytes).unwrap_or(json!({})))
}

fn auth_resp(fail: auth::AuthFail) -> Response {
    let status = fail.status;
    (status, Json(fail.body)).into_response()
}

fn err_json(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

fn err_json_with(status: StatusCode, error: &str, extra: Value) -> Response {
    let mut map = Map::new();
    map.insert("error".into(), json!(error));
    if let Value::Object(entries) = extra {
        for (k, v) in entries {
            map.insert(k, v);
        }
    }
    (status, Json(Value::Object(map))).into_response()
}

pub fn import_gate_pub(state: &AppState) -> Option<Response> {
    import_gate(state)
}

fn import_gate(state: &AppState) -> Option<Response> {
    if state.import_in_progress.load(Ordering::Acquire) {
        return Some(err_json(StatusCode::CONFLICT, "Another import is already in progress"));
    }
    if state.inlay_compress.load(Ordering::Acquire)
        || state.server_backup_in_progress.load(Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(Ordering::Acquire)
    {
        return Some(err_json(StatusCode::CONFLICT, "Another import or backup operation is already in progress"));
    }
    None
}

fn inlay_path_change_gate(state: &AppState) -> Option<Response> {
    if state.inlay_path_change_in_progress.load(Ordering::Acquire) {
        return Some(err_json(StatusCode::CONFLICT, "Inlay storage path change is in progress"));
    }
    None
}

struct RouteImportFlag(Arc<AppState>);
impl Drop for RouteImportFlag {
    fn drop(&mut self) {
        self.0.import_in_progress.store(false, Ordering::Release);
    }
}

fn try_acquire_import_flag(state: &Arc<AppState>) -> Result<RouteImportFlag, Response> {
    if state.inlay_compress.load(Ordering::Acquire)
        || state.server_backup_in_progress.load(Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(Ordering::Acquire)
    {
        return Err(err_json(StatusCode::CONFLICT, "Another import or backup operation is already in progress"));
    }
    if state
        .import_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(err_json(StatusCode::CONFLICT, "Another import is already in progress"));
    }
    if state.inlay_compress.load(Ordering::Acquire)
        || state.server_backup_in_progress.load(Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(Ordering::Acquire)
    {
        state.import_in_progress.store(false, Ordering::Release);
        return Err(err_json(StatusCode::CONFLICT, "Another import or backup operation is already in progress"));
    }
    Ok(RouteImportFlag(state.clone()))
}

struct InlayCompressGuard(Arc<AppState>);
impl Drop for InlayCompressGuard {
    fn drop(&mut self) {
        self.0.inlay_compress.store(false, Ordering::Release);
    }
}

fn try_acquire_inlay_compress(state: &Arc<AppState>) -> Result<InlayCompressGuard, Response> {
    if state.import_in_progress.load(Ordering::Acquire)
        || state.server_backup_in_progress.load(Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(Ordering::Acquire)
    {
        return Err(err_json(StatusCode::CONFLICT, "Inlay compression, backup, or import is already in progress"));
    }
    if state
        .inlay_compress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(err_json(StatusCode::CONFLICT, "Inlay compression or import is already in progress"));
    }
    if state.import_in_progress.load(Ordering::Acquire)
        || state.server_backup_in_progress.load(Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(Ordering::Acquire)
    {
        state.inlay_compress.store(false, Ordering::Release);
        return Err(err_json(StatusCode::CONFLICT, "Inlay compression, backup, or import is already in progress"));
    }
    Ok(InlayCompressGuard(state.clone()))
}

struct InlayPathChangeGuard(Arc<AppState>);
impl Drop for InlayPathChangeGuard {
    fn drop(&mut self) {
        self.0.inlay_path_change_in_progress.store(false, Ordering::Release);
    }
}

fn try_acquire_inlay_path_change(state: &Arc<AppState>) -> Result<InlayPathChangeGuard, Response> {
    if state.import_in_progress.load(Ordering::Acquire)
        || state.inlay_compress.load(Ordering::Acquire)
        || state.server_backup_in_progress.load(Ordering::Acquire)
    {
        return Err(err_json(StatusCode::CONFLICT, "Another import, compression, or backup operation is already in progress"));
    }
    if state
        .inlay_path_change_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(err_json(StatusCode::CONFLICT, "Inlay storage path change is already in progress"));
    }
    if state.import_in_progress.load(Ordering::Acquire)
        || state.inlay_compress.load(Ordering::Acquire)
        || state.server_backup_in_progress.load(Ordering::Acquire)
    {
        state.inlay_path_change_in_progress.store(false, Ordering::Release);
        return Err(err_json(StatusCode::CONFLICT, "Another import, compression, or backup operation is already in progress"));
    }
    Ok(InlayPathChangeGuard(state.clone()))
}

fn query_param_i64(q: &Value, name: &str) -> Option<i64> {
    let v = q.get(name)?;
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return f.is_finite().then_some(f as i64);
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| f as i64)
}

fn query_param_u64(q: &Value, name: &str) -> Option<u64> {
    query_param_i64(q, name).filter(|n| *n >= 0).map(|n| n as u64)
}

fn json_byte_len_without_key(value: &Value, omitted_key: Option<&str>) -> u64 {
    use serde::ser::{SerializeMap, Serializer as _};
    struct CountingWriter(u64);
    impl std::io::Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len() as u64);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut cw = CountingWriter(0);
    if let (Some(omit), Some(obj)) = (omitted_key, value.as_object()) {
        let mut ser = serde_json::Serializer::new(&mut cw);
        if let Ok(mut map) = ser.serialize_map(Some(obj.len().saturating_sub(usize::from(obj.contains_key(omit))))) {
            for (k, v) in obj {
                if k != omit {
                    let _ = map.serialize_entry(k, v);
                }
            }
            let _ = map.end();
        }
        return cw.0;
    }
    let _ = serde_json::to_writer(&mut cw, value);
    cw.0
}

fn db_cache_cached(state: &AppState) -> Option<Arc<Value>> {
    state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.clone()
}

fn db_cache_view(state: &AppState) -> Option<Arc<Value>> {
    let cached = db_cache_cached(state);
    if cached.is_some() {
        return cached;
    }
    // server.cjs reads dbCache lazily; a cold load pulls from disk.
    let _ = load_db_cache_if_missing(state);
    db_cache_cached(state)
}

fn compute_db_etag(_state: &AppState, view: &Value) -> String {
    md5_hex(&encode_risu_save_legacy(view))
}

fn strip_for_client(state: &AppState, db_obj: &Value, reconcile: bool) -> Value {
    let chat_stripped = crate::chat_store::strip_chats_from_db(db_obj);
    let activate = if reconcile { Activate::Reconcile } else { Activate::Yes };
    manifests::strip_asset_manifests(&state.db, &state.manifests, &chat_stripped, activate)
        .map(|(db, _)| db)
        .unwrap_or_else(|_| chat_stripped)
}

fn hydrate_for_disk(state: &AppState, client_db: &Value) -> Value {
    let full = crate::chat_store::reassemble_full_db(&state.chat_store, client_db);
    manifests::hydrate_asset_manifests(&state.manifests, &full).unwrap_or(full)
}

fn load_db_cache_if_missing(state: &AppState) -> Result<bool, String> {
    if state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.is_some() {
        return Ok(true);
    }
    // A body saved while the cache was cold sits only in the chat store until
    // the debounced persist; the rebuild below would drop it. Write it first.
    flush_pending_db(state)?;
    let Some(raw) = state.db.kv_get(DB_BLOB_KEY) else { return Ok(false) };
    let decoded = decode_database_with_persistent_chat_ids(state, &raw);
    let Ok((db_obj, _)) = decoded else { return Ok(false) };
    let db_obj = backups::init_chat_store_from_disk(state, &db_obj);
    let view0 = strip_for_client(state, &db_obj, true);
    let view = normalize_json(&view0);
    let view_arc = Arc::new(view);
    let hash = calculate_hash(&view_arc);
    let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.set_db_arc(view_arc);
    cache.loaded = true;
    cache.hash = hash;
    Ok(true)
}

fn persist_retry_ms() -> u64 {
    std::env::var("POCKETRISU_PERSIST_RETRY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30_000)
}

fn record_persist_failure(state: &AppState, message: String, attempted_size: Option<usize>, source: &'static str) {
    let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = &cache.last_persist_failure {
        if prev.source == source && prev.message == message && prev.attempted_size == attempted_size {
            return;
        }
    }
    cache.last_persist_failure = Some(crate::state::PersistWarning {
        timestamp: now_ms(),
        message,
        attempted_size,
        source,
    });
}

fn clear_persist_failure(state: &AppState) {
    let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.last_persist_failure = None;
}

struct PersistFail {
    message: String,
    attempted_size: Option<usize>,
}

struct FlushingGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for FlushingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn schedule_db_persist(state: Arc<AppState>, source: &'static str) {
    schedule_db_persist_after(state, source, 5000);
}

fn schedule_db_persist_after(state: Arc<AppState>, source: &'static str, delay_ms: u64) {
    let my_gen = {
        let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = cache.persisting.take() {
            prev.abort();
        }
        cache.persist_queued = true;
        cache.write_seq = cache.write_seq.wrapping_add(1);
        cache.persist_timer_gen = cache.persist_timer_gen.wrapping_add(1);
        cache.persist_timer_gen
    };
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let state2 = state.clone();
        let abort = rt
            .spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                let _patch_guard = state2.patch_lock.lock().await;
                let still_mine = {
                    let mut cache = state2.db_cache.lock().unwrap_or_else(|e| e.into_inner());
                    let matches = cache.persist_timer_gen == my_gen && cache.persist_queued;
                    if matches {
                        // Detach own handle before flush_pending_db_unlocked so it cannot self-abort.
                        cache.persisting = None;
                    }
                    matches
                };
                if !still_mine {
                    return;
                }
                let state_block = state2.clone();
                let res = tokio::task::spawn_blocking(move || flush_pending_db_unlocked(&state_block))
                    .await
                    .unwrap_or_else(|_| Err("Database persist task panicked".to_string()));
                if res.is_err() {
                    let has_work = {
                        let cache = state2.db_cache.lock().unwrap_or_else(|e| e.into_inner());
                        cache.db.is_some() || !state2.chat_store.is_empty()
                    };
                    if has_work {
                        schedule_db_persist_after(state2.clone(), source, persist_retry_ms());
                    }
                }
            })
            .abort_handle();
        let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.persist_timer_gen == my_gen {
            cache.persisting = Some(abort);
        } else {
            abort.abort();
        }
    }
    let _ = source;
}

fn persist_db_cache_unlocked(state: &AppState) -> Result<Option<String>, PersistFail> {
    // server.cjs persistDbCacheWithChats: the elapsed wall time of a
    // successful write is reported to the next /api/patch as lastPersistMs.
    let persist_started = std::time::Instant::now();
    // The CACHED view only — db_cache_view() would cold-load, and the cold
    // load flushes, which is how a flush used to recurse into itself.
    let (cached, snap_seq) = {
        let cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        (cache.db.clone(), cache.write_seq)
    };
    // writePendingDb, cold branch: no stripped cache but the store has bodies.
    // Merge them onto what disk holds and write through without caching.
    if cached.is_none() {
        ensure_chat_store(state);
        if state.chat_store.is_empty() {
            return Ok(None);
        }
        let raw = state
            .db
            .kv_get(DB_BLOB_KEY)
            .ok_or_else(|| PersistFail { message: "Database blob missing".into(), attempted_size: None })?;
        let (db_obj, _) = decode_database_with_persistent_chat_ids(state, &raw)
            .map_err(|e| PersistFail { message: e.to_string(), attempted_size: None })?;
        let stripped = normalize_json(&strip_for_client(state, &db_obj, true));
        let full = hydrate_for_disk(state, &stripped);
        let encoded = encode_risu_save_legacy(&full);
        let attempted = encoded.len();
        state
            .db
            .kv_set(DB_BLOB_KEY, &encoded)
            .map_err(|e| PersistFail { message: e.to_string(), attempted_size: Some(attempted) })?;
        let _ = state.db.create_backup_and_rotate(false);
        state.last_db_persist_ms.store(persist_started.elapsed().as_millis() as i64, Ordering::Relaxed);
        return Ok(Some(String::new()));
    }
    let view = cached.ok_or_else(|| PersistFail { message: "Database cache empty".into(), attempted_size: None })?;
    ensure_chat_store(state);
    let full = hydrate_for_disk(state, &view);
    if !crate::archive::find_stub_flag_loss_chats(&full).is_empty() {
        invalidate_db_cache(state);
        return Ok(None);
    }
    // server.cjs persistDbCacheWithChats: a character that came back from the
    // archive still has bodiless `_stub` chats after reassembly — refill them
    // from its archive rows instead of writing stubs over the bodies.
    let full = if !crate::archive::find_unmerged_archived_chats(state, &full).is_empty() {
        crate::archive::restore_archived_chats_for_disk(state, &full)
    } else {
        full
    };
    let encoded = encode_risu_save_legacy(&full);
    let attempted = encoded.len();
    state
        .db
        .kv_set(DB_BLOB_KEY, &encoded)
        .map_err(|e| PersistFail { message: e.to_string(), attempted_size: Some(attempted) })?;
    // server.cjs persistDbCacheWithChats: rebuild the store from what just
    // landed on disk so characters that left the db (archived, removed) drop out.
    let still_current = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).write_seq == snap_seq;
    if still_current {
        let mut full = full;
        state.chat_store.init_from_disk(&mut full);
        let client_view = normalize_json(&strip_for_client(state, &full, true));
        let etag = compute_db_etag(state, &client_view);
        {
            let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.write_seq == snap_seq {
                cache.set_db(client_view);
                cache.etag = etag.clone();
                cache.persisted_seq = snap_seq;
            }
        }
        *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
        let _ = state.db.create_backup_and_rotate(false);
        state.last_db_persist_ms.store(persist_started.elapsed().as_millis() as i64, Ordering::Relaxed);
        return Ok(Some(etag));
    }
    let _ = state.db.create_backup_and_rotate(false);
    state.last_db_persist_ms.store(persist_started.elapsed().as_millis() as i64, Ordering::Relaxed);
    Ok(None)
}

/// For callers already holding `state.patch_lock` (e.g. `main.rs` shutdown).
pub fn flush_pending_db_unlocked_pub(state: &AppState) -> Result<(), String> {
    flush_pending_db_unlocked(state)
}

/// For blocking callers that do NOT already hold `state.patch_lock`
/// (e.g. `backups::export_backup_route` on `spawn_blocking`).
pub fn flush_pending_db_pub(state: &AppState) -> Result<(), String> {
    let _patch_guard = state.patch_lock.blocking_lock();
    flush_pending_db_unlocked(state)
}

fn flush_pending_db_unlocked(state: &AppState) -> Result<(), String> {
    let _persist_guard = state.persist_serialize.lock().unwrap_or_else(|e| e.into_inner());
    let (queued, cold_store, flushing_flag, snap_seq) = {
        let cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        (
            cache.persist_queued,
            cache.db.is_none() && !state.chat_store.is_empty(),
            cache.flushing.clone(),
            cache.write_seq,
        )
    };
    if !queued && !cold_store {
        return Ok(());
    }
    if flushing_flag.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    let _flushing_guard = FlushingGuard(flushing_flag);
    let handle = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).persisting.take();
    if let Some(handle) = handle {
        handle.abort();
    }
    match persist_db_cache_unlocked(state) {
        Ok(Some(_)) => {
            clear_persist_failure(state);
            let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.write_seq == snap_seq {
                cache.persist_queued = false;
                cache.persisted_seq = snap_seq;
            }
            Ok(())
        }
        Ok(None) => {
            // Either no-op or invalidated by safety guard.
            let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.write_seq == snap_seq {
                cache.persist_queued = false;
            }
            Ok(())
        }
        Err(fail) => {
            state.log_store.add_server_log("error", &format!("[persist] Error saving database.bin: {}", fail.message));
            record_persist_failure(state, fail.message.clone(), fail.attempted_size, "flush");
            let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.persist_queued = true;
            Err(fail.message)
        }
    }
}

fn flush_pending_db(state: &AppState) -> Result<(), String> {
    flush_pending_db_unlocked(state)
}

const MAX_PUBLIC_JSON_BYTES: usize = 2 * 1024 * 1024;

/// Internal authentication secrets mirrored in SQLite KV for legacy Rust callers.
/// Must never be exposed, overwritten, deleted, or listed via client KV endpoints.
fn is_internal_secret_kv_key(key: &str) -> bool {
    matches!(key, "jwtSecret" | "clientPassword")
}

fn is_regular_non_symlink(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| !meta.file_type().is_symlink() && meta.is_file())
        .unwrap_or(false)
}

async fn read_reqwest_json_bounded(mut resp: reqwest::Response, limit: usize) -> Option<Value> {
    if let Some(len) = resp.content_length() {
        if len > limit as u64 {
            return None;
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len().saturating_add(chunk.len()) > limit {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice::<Value>(&buf).ok()
}

fn session_cookie_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(token) = auth::parse_session_cookie(headers) else { return false };
    let now = now_ms();
    state
        .sessions
        .blocking_entries()
        .into_iter()
        .any(|s| auth::timing_safe_string_equal(&s.token, &token) && s.expires_at > now)
}

fn read_chat_delta_base(headers: &HeaderMap) -> Option<(i64, String)> {
    let count = headers.get("x-chat-base-count").and_then(|v| v.to_str().ok())?.trim().parse::<i64>().ok()?;
    let fp = headers.get("x-chat-base-fp").and_then(|v| v.to_str().ok())?;
    if fp.is_empty() || count < 1 {
        return None;
    }
    Some((count, fp.to_string()))
}

fn chat_prefix_matches(chat: &Value, base: &(i64, String)) -> bool {
    let messages = chat.get("message").and_then(|m| m.as_array());
    let Some(messages) = messages else { return false };
    let count = base.0 as usize;
    if count > messages.len() {
        return false;
    }
    let fingerprints: Vec<String> = messages[..count].iter().map(message_fingerprint).collect();
    prefix_fingerprint(&fingerprints, count) == base.1
}

fn send_chat_content(headers: &HeaderMap, chat: Value) -> Response {
    let base = read_chat_delta_base(headers);
    let mut out_headers = HeaderMap::new();
    out_headers.insert("vary", HeaderValue::from_static("x-chat-base-count, x-chat-base-fp"));
    out_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    let body = if let Some(base) = &base {
        if chat_prefix_matches(&chat, base) {
            let mut next = chat.as_object().unwrap().clone();
            let rest: Vec<Value> =
                chat.get("message").and_then(|m| m.as_array()).unwrap().iter().skip(base.0 as usize).cloned().collect();
            next.insert("message".into(), Value::Array(rest));
            out_headers.insert("x-chat-delta-base", HeaderValue::from_str(&base.0.to_string()).unwrap());
            Value::Object(next)
        } else {
            chat
        }
    } else {
        chat
    };
    let mut res = Response::new(Body::from(encode_risu_save_legacy(&body)));
    *res.headers_mut() = out_headers;
    res
}

fn server_root_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn default_backups_dir(state: &AppState) -> PathBuf {
    std::env::current_dir()
        .map(|cwd| cwd.join("backups"))
        .unwrap_or_else(|_| state.backups_dir.clone())
}

async fn backups_dir(state: &AppState) -> PathBuf {
    let root = server_root_dir();
    let extra_roots = std::env::var("POCKETRISU_ALLOWED_BACKUP_ROOTS").ok();
    let default_dir = default_backups_dir(state);
    let configured = {
        let guard = state.backups_dir_config.lock().await.clone();
        guard.or_else(|| {
            state
                .db
                .kv_get(BACKUP_PATH_CONFIG_KEY)
                .map(|v| String::from_utf8_lossy(&v).trim().to_string())
                .filter(|s| !s.is_empty())
        })
    };
    if let Some(raw) = configured {
        if let Ok((validated, _)) = path_guard::validate_backup_dir_path(
            &raw,
            &root,
            extra_roots.as_deref(),
            Some(&state.save_dir),
        ) {
            return validated;
        }
    }
    if !default_dir.exists() {
        let _ = std::fs::create_dir_all(&default_dir);
    }
    default_dir
}

fn is_snapshot_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix(DB_BACKUP_PREFIX) else { return false };
    let Some(ts) = rest.strip_suffix(".bin") else { return false };
    !ts.is_empty() && ts.chars().all(|c| c.is_ascii_digit())
}

fn snapshot_plugin_id(key: &str) -> String {
    key.strip_prefix(DB_BACKUP_PREFIX).and_then(|s| s.strip_suffix(".bin")).unwrap_or("").to_string()
}

/// server.cjs snapshotUsage: bytes is the MARGINAL disk cost (footprint +
/// plugin bytes only this snapshot references); logicalBytes is what the
/// snapshots would cost without dedup.
fn snapshot_usage(state: &AppState) -> (i64, i64, i64) {
    let mut count = 0;
    let mut bytes = 0i64;
    let mut logical = 0i64;
    let plugin_sizes = PluginStorage::all_snapshot_sizes(&state.db);
    for key in state.db.list_snapshot_keys() {
        count += 1;
        let footprint = state.db.snapshot_cost(&key).unwrap_or(0) as i64;
        let (plugin_marginal, plugin_logical) = plugin_sizes.get(&snapshot_plugin_id(&key)).copied().unwrap_or((0, 0));
        bytes += footprint + plugin_marginal as i64;
        logical += state.db.kv_size(&key).unwrap_or(0) as i64 + plugin_logical as i64;
    }
    (count, bytes, logical)
}

fn disk_free_stat(dir: &std::path::Path) -> (Option<i64>, Option<i64>) {
    let free = fs4::available_space(dir).ok().map(|v| v as i64);
    let total = fs4::total_space(dir).ok().map(|v| v as i64);
    (free, total)
}

fn stat_size(path: &std::path::Path) -> i64 {
    std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0)
}

fn stat_mtime_ms(path: &std::path::Path) -> Option<f64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as f64)
}

fn sum_inlay_fs_bytes(state: &AppState) -> u64 {
    inlay::directory_inlay_bytes(&state.inlay_dir())
}

fn estimate_server_backup_size_with(
    state: &AppState,
    db_blob_size: u64,
    assets_bytes: u64,
    inlay_meta_bytes: u64,
    archive_bytes: u64,
    inlay_fs_bytes: u64,
) -> u64 {
    let mut total = db_blob_size
        .saturating_add(assets_bytes)
        .saturating_add(inlay_meta_bytes)
        .saturating_add(archive_bytes)
        .saturating_add(inlay_fs_bytes);
    for (_, size) in PluginStorage::list(&state.db) {
        total = total.saturating_add(size);
    }
    if let Ok(entries) = crate::cold_storage::list_cold_storage_backup_entries(&state.db) {
        for entry in entries {
            total = total.saturating_add(entry.size as u64);
        }
    }
    total
}

fn estimate_server_backup_size(state: &AppState) -> u64 {
    let db_blob_size = state.db.kv_size(DB_BLOB_KEY).unwrap_or(0);
    let assets_bytes: u64 = state
        .db
        .kv_list_with_sizes("assets/")
        .unwrap_or_default()
        .iter()
        .map(|(_, s)| *s)
        .fold(0u64, u64::saturating_add);
    let inlay_meta_bytes: u64 = state
        .db
        .kv_list_with_sizes("inlay_meta/")
        .unwrap_or_default()
        .iter()
        .map(|(_, s)| *s)
        .fold(0u64, u64::saturating_add);
    let archive_bytes: u64 = state
        .db
        .kv_list_with_sizes("archive/")
        .unwrap_or_default()
        .iter()
        .map(|(_, s)| *s)
        .fold(0u64, u64::saturating_add);
    let inlay_fs_bytes = sum_inlay_fs_bytes(state);
    estimate_server_backup_size_with(
        state,
        db_blob_size,
        assets_bytes,
        inlay_meta_bytes,
        archive_bytes,
        inlay_fs_bytes,
    )
}

fn password_of(state: &AppState) -> String {
    state.client_password.lock().unwrap().clone().unwrap_or_default()
}

fn app_root_dir(state: &AppState) -> PathBuf {
    if let Some(dir) = std::env::var("POCKETRISU_APP_DIR").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("package.json").is_file() {
            return cwd;
        }
        if let Some(parent) = state.dist_dir.as_ref().and_then(|d| d.parent()) {
            if parent.join("package.json").is_file() {
                return parent.to_path_buf();
            }
        }
        return cwd;
    }
    state
        .dist_dir
        .as_ref()
        .and_then(|d| d.parent())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn current_version_from(root: &std::path::Path) -> String {
    let text = std::fs::read_to_string(root.join("package.json")).unwrap_or_default();
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("version").and_then(|v| v.as_str()).map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "0.0.0".into())
}

fn current_version(state: &AppState) -> String {
    current_version_from(&app_root_dir(state))
}

fn update_check_url() -> String {
    std::env::var("RISU_UPDATE_URL").unwrap_or_else(|_| "https://risu-update-worker.nodridan.workers.dev/check".into())
}

fn update_check_disabled() -> bool {
    std::env::var("RISU_UPDATE_CHECK").map(|v| v == "false").unwrap_or(false)
}

fn public_stats_disabled() -> bool {
    std::env::var("RISU_PUBLIC_STATS_CHECK").map(|v| v == "false").unwrap_or(false)
}

fn replace_trailing_check(url: &str, suffix: &str) -> String {
    match url.strip_suffix("/check") {
        Some(prefix) => format!("{prefix}{suffix}"),
        None => url.to_string(),
    }
}

fn tunnel_disabled() -> bool {
    std::env::var("RISU_TUNNEL_DISABLED").map(|v| v == "true").unwrap_or(false)
}

fn deployment_type_from(root: &std::path::Path) -> String {
    if let Some(explicit) = std::env::var("POCKETRISU_DEPLOYMENT_TYPE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return explicit;
    }
    if root.join(".portable").exists() {
        return "portable".into();
    }
    if root.join(".git").exists() {
        return "git".into();
    }
    if std::path::Path::new("/.dockerenv").exists() {
        return "docker".into();
    }
    if std::fs::read_to_string("/proc/1/cgroup")
        .ok()
        .is_some_and(|c| c.contains("docker") || c.contains("containerd"))
    {
        return "docker".into();
    }
    if cfg!(target_os = "android") {
        return "termux".into();
    }
    "unknown".into()
}

fn deployment_type(state: &AppState) -> String {
    deployment_type_from(&app_root_dir(state))
}

fn node_platform_arch() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    };
    format!("{os}-{arch}")
}

fn build_update_check_url(
    base: &str,
    version: &str,
    deployment: &str,
    os_arch: &str,
    instance_id: &str,
    lang: Option<&str>,
) -> Option<String> {
    let mut parsed = url::Url::parse(base).ok()?;
    {
        let mut pairs = parsed.query_pairs_mut();
        pairs.append_pair("v", version);
        pairs.append_pair("d", deployment);
        pairs.append_pair("os", os_arch);
        pairs.append_pair("id", instance_id);
        if let Some(raw_lang) = lang.filter(|s| !s.is_empty()) {
            let clipped: String = raw_lang.chars().take(16).collect();
            pairs.append_pair("l", &clipped);
        }
    }
    Some(parsed.into())
}

fn x_session_id_of(headers: &HeaderMap) -> Option<String> {
    httpx::header_str(headers, "x-session-id")
}

fn format_lan_url(scheme: &str, ip: std::net::IpAddr, port: u16) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => format!("{scheme}://{v4}:{port}"),
        std::net::IpAddr::V6(v6) => format!("{scheme}://[{v6}]:{port}"),
    }
}

fn lan_urls_for(
    port: u16,
    is_https: bool,
    bound_host: Option<std::net::IpAddr>,
    ifaces: &[std::net::IpAddr],
) -> Vec<String> {
    let scheme = if is_https { "https" } else { "http" };
    if let Some(ip) = bound_host {
        let is_loopback = match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        };
        if is_loopback {
            return Vec::new();
        }
        if !ip.is_unspecified() {
            return vec![format_lan_url(scheme, ip, port)];
        }
    }
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for ip in ifaces {
        if ip.is_loopback() {
            continue;
        }
        if let std::net::IpAddr::V4(v4) = ip {
            let url = format!("{scheme}://{v4}:{port}");
            if seen.insert(url.clone()) {
                urls.push(url);
            }
        }
    }
    urls
}

fn lan_urls(state: &AppState) -> Vec<String> {
    let port = {
        let p = state.port.load(Ordering::Relaxed);
        if p > 0 { p } else { DEFAULT_PORT }
    };
    let is_https = state.is_https.load(Ordering::Relaxed);
    let bound_host = *state.bound_host.lock().unwrap_or_else(|e| e.into_inner());
    let ifaces: Vec<std::net::IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| i.ip())
        .collect();
    lan_urls_for(port, is_https, bound_host, &ifaces)
}

// ── Static serving ───────────────────────────────────────────────────────────

fn static_mime_from_ext(ext: &str, bytes: &[u8]) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json; charset=utf-8",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "xml" => "application/xml; charset=utf-8",
        "txt" | "lua" => "text/plain; charset=utf-8",
        _ => inlay::mime_from_ext(ext, bytes),
    }
}

fn serve_asset(
    dist_dir: &std::path::Path,
    relative: &str,
    immutable: bool,
    is_head: bool,
    if_none_match: Option<&str>,
) -> Response {
    // Exact-case walk: macOS/Windows FS are case-insensitive, but aliases like
    // /API/leak.txt must not resolve to dist/api/leak.txt. Reject symlinks at
    // every segment and verify the canonical target stays inside dist_dir.
    let Ok(canonical_dist) = std::fs::canonicalize(dist_dir) else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let mut dir = canonical_dist.clone();
    let mut found = false;
    let segments: Vec<&str> = relative.split('/').collect();
    for (i, seg) in segments.iter().enumerate() {
        let Ok(rd) = std::fs::read_dir(&dir) else { return err_json(StatusCode::NOT_FOUND, "Not found") };
        let matched = rd.filter_map(|e| e.ok()).find(|e| e.file_name() == OsStr::new(seg));
        let Some(entry) = matched else {
            return err_json(StatusCode::NOT_FOUND, "Not found");
        };
        if entry.file_type().map(|t| t.is_symlink()).unwrap_or(true) {
            return err_json(StatusCode::NOT_FOUND, "Not found");
        }
        dir = dir.join(seg);
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            return err_json(StatusCode::NOT_FOUND, "Not found");
        };
        if meta.file_type().is_symlink() {
            return err_json(StatusCode::NOT_FOUND, "Not found");
        }
        if i + 1 == segments.len() {
            found = meta.is_file();
        }
    }
    if !found {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    }
    let Ok(candidate) = std::fs::canonicalize(&dir) else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    if !candidate.starts_with(&canonical_dist) {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    }
    let Ok(meta) = std::fs::metadata(&candidate) else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let size = meta.len();
    let etag = format!("\"{mtime_ms}-{size}\"");
    let cache = if immutable { "public, max-age=31536000, immutable" } else { "public, max-age=0" };
    if if_none_match.map(str::trim) == Some(etag.as_str()) {
        let mut res = Response::new(Body::empty());
        *res.status_mut() = StatusCode::NOT_MODIFIED;
        res.headers_mut().insert("cache-control", HeaderValue::from_static(cache));
        if let Ok(v) = HeaderValue::from_str(&etag) {
            res.headers_mut().insert("etag", v);
        }
        return res;
    }
    let ext = relative.rsplit('.').next().unwrap_or("");
    if is_head {
        let mime = static_mime_from_ext(ext, &[]);
        let mut res = Response::new(Body::empty());
        res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_str(mime).unwrap());
        res.headers_mut().insert("cache-control", HeaderValue::from_static(cache));
        if let Ok(v) = HeaderValue::from_str(&size.to_string()) {
            res.headers_mut().insert(header::CONTENT_LENGTH, v);
        }
        if let Ok(v) = HeaderValue::from_str(&etag) {
            res.headers_mut().insert("etag", v);
        }
        return res;
    }
    let Ok(bytes) = std::fs::read(&candidate) else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let mime = static_mime_from_ext(ext, &bytes);
    let mut res = Response::new(Body::from(bytes));
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_str(mime).unwrap());
    res.headers_mut().insert("cache-control", HeaderValue::from_static(cache));
    if let Ok(v) = HeaderValue::from_str(&etag) {
        res.headers_mut().insert("etag", v);
    }
    res
}

async fn healthz_route() -> Response {
    httpx::json_response(&serde_json::json!({ "status": "ok" }))
}

fn inject_node_flags(html: &str) -> String {
    const SCRIPT: &str = "<script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true</script>";
    let lower = html.to_ascii_lowercase();
    if let Some(start) = lower.find("<head") {
        if let Some(rel_end) = lower[start..].find('>') {
            let insert_at = start + rel_end + 1;
            let mut out = String::with_capacity(html.len() + SCRIPT.len());
            out.push_str(&html[..insert_at]);
            out.push_str(SCRIPT);
            out.push_str(&html[insert_at..]);
            return out;
        }
    }
    html.to_string()
}

async fn index_handler(State(state): State<Arc<AppState>>) -> Response {
    let Some(dist) = state.dist_dir.clone() else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let Ok(html) = tokio::fs::read_to_string(dist.join("index.html")).await else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let mut res = Response::new(Body::from(inject_node_flags(&html)));
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache"));
    res
}

async fn static_handler(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let if_none_match = req
        .headers()
        .get("if-none-match")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let Some(dist) = state.dist_dir.clone() else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let raw = uri.path();
    let path = raw.strip_prefix('/').unwrap_or(raw).to_string();
    if path.is_empty() {
        return index_handler(State(state)).await;
    }
    if path.ends_with('/') || path.starts_with('/')
        || path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
        || path == "api" || path.starts_with("api/")
        || path == "proxy" || path.starts_with("proxy/") || path.starts_with("proxy-stream-jobs/")
        || path == "hub-proxy" || path.starts_with("hub-proxy/")
    {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    }
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return err_json(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }
    let is_head = method == axum::http::Method::HEAD;
    let immutable = path.starts_with("assets/");
    tokio::task::spawn_blocking(move || serve_asset(&dist, &path, immutable, is_head, if_none_match.as_deref()))
        .await
        .unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

// ── Auth / session routes ────────────────────────────────────────────────────

const TERMUX_NOTIFY_LIMIT: u32 = 30;
const TERMUX_NOTIFY_WINDOW_MS: u64 = 30_000;
const GLOBAL_RATE_LIMIT: u32 = 6000;
const GLOBAL_RATE_WINDOW_MS: u64 = 60_000;

async fn global_rate_limit_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path();
    let is_rate_limited_route = path.starts_with("/api/")
        || path == "/proxy"
        || path == "/proxy2"
        || path.starts_with("/hub-proxy/")
        || path.starts_with("/proxy-stream-jobs");
    if !is_rate_limited_route {
        return next.run(req).await;
    }
    let peer_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_else(|| "local".to_string());
    let key = format!("global:{peer_ip}");
    let (allowed, _) = state
        .rate_limiters
        .hit(&key, GLOBAL_RATE_LIMIT, GLOBAL_RATE_WINDOW_MS);
    if !allowed {
        let mut res = err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please wait and try again later.",
        );
        res.headers_mut()
            .insert("ratelimit-limit", HeaderValue::from_static("6000"));
        return res;
    }
    let mut res = next.run(req).await;
    if !res.headers().contains_key("ratelimit-limit") {
        res.headers_mut()
            .insert("ratelimit-limit", HeaderValue::from_static("6000"));
    }
    res
}

async fn termux_notify(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: httpx::MaybeConnectInfo,
    body: Body,
) -> Response {
    let with_limit = |mut res: Response| {
        res.headers_mut()
            .insert("ratelimit-limit", HeaderValue::from_static("30"));
        res
    };
    let peer_ip = remote
        .0
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|| "local".to_string());
    let (allowed, _) = state.rate_limiters.hit(
        &format!("termux-notify:{peer_ip}"),
        TERMUX_NOTIFY_LIMIT,
        TERMUX_NOTIFY_WINDOW_MS,
    );
    if !allowed {
        return with_limit(err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many notification requests. Please wait and try again later.",
        ));
    }
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return with_limit(auth_resp(fail));
    }
    // server.cjs termux-notify: any proxy-forwarding header means the request
    // did not originate on this device.
    let forwarded = ["x-forwarded-for", "forwarded", "x-real-ip", "cf-connecting-ip"]
        .iter()
        .any(|h| {
            headers
                .get_all(*h)
                .iter()
                .any(|v| v.to_str().map(|s| !s.trim().is_empty()).unwrap_or(true))
        });
    if !auth::is_loopback_remote(remote.0) || forwarded {
        return with_limit(err_json(StatusCode::FORBIDDEN, "localhost only"));
    }
    let prefix = std::env::var("PREFIX").unwrap_or_default();
    if prefix.is_empty() {
        return with_limit(err_json(StatusCode::SERVICE_UNAVAILABLE, "Termux environment not available"));
    }
    let bin = format!("{prefix}/bin/termux-notification");
    if !std::path::Path::new(&bin).exists() {
        return with_limit(err_json(StatusCode::SERVICE_UNAVAILABLE, "termux-notification not installed"));
    }
    let body = match lenient_json(&headers, body).await {
        Ok(val) => val,
        Err(resp) => return with_limit(resp),
    };
    let elapsed_text = body
        .get("elapsedMs")
        .and_then(|v| v.as_f64())
        .map(|ms| format!("{:.1}s", ms / 1000.0))
        .unwrap_or_else(|| "time unavailable".to_string());
    let character = body.get("character").and_then(|v| v.as_str()).unwrap_or("").trim().chars().take(80).collect::<String>();
    let title = if character.is_empty() { "PocketRisu".to_string() } else { format!("PocketRisu · {character}") };
    let content = format!("Response complete · {elapsed_text}");
    let output = tokio::process::Command::new(&bin)
        .args(["--id", "8472", "--title", &title, "--content", &content, "--priority", "high", "--sound"])
        .kill_on_drop(true)
        .status();
    // server.cjs: 10s budget, then the child is killed and the client gets 504.
    let output = match tokio::time::timeout(std::time::Duration::from_secs(10), output).await {
        Ok(result) => result,
        Err(_) => return with_limit(err_json(StatusCode::GATEWAY_TIMEOUT, "notification timed out")),
    };
    match output {
        Ok(status) if status.success() => with_limit(Json(json!({ "ok": true })).into_response()),
        _ => with_limit(err_json(StatusCode::INTERNAL_SERVER_ERROR, "notification failed")),
    }
}

async fn test_auth(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let password = password_of(&state);
    let same_host = auth::is_same_host_browser_request(
        &headers,
        headers.get("host").and_then(|v| v.to_str().ok()),
    );
    let body = if password.is_empty() {
        json!({ "status": "unset", "setupCodeRequired": true })
    } else if auth::check_auth(&state, &headers, false).is_ok()
        || (same_host && session_cookie_ok(&state, &headers))
    {
        json!({ "status": "success", "token": auth::create_server_jwt(&state.jwt_secret.lock().unwrap_or_else(|e| e.into_inner())) })
    } else {
        json!({ "status": "incorrect" })
    };
    let mut out = Json(body).into_response();
    // server.cjs test_auth: only add cache-control — replacing the whole
    // header map wiped the JSON content-type.
    out.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    out
}

async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: httpx::MaybeConnectInfo,
    raw: Body,
) -> Response {
    let mut res = match lenient_json(&headers, raw).await {
        Ok(body) => login_inner(&state, &headers, remote.0, body),
        Err(resp) => resp,
    };
    // server.cjs /api/login: res.setHeader('cache-control', 'no-store') — on
    // every response the handler produces, errors included.
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    res
}

fn login_inner(
    state: &AppState,
    _headers: &HeaderMap,
    remote: Option<std::net::SocketAddr>,
    body: Value,
) -> Response {
    if let Some((_, limit)) = auth::rate_limit(state, "login", remote, 10, 30_000) {
        return err_json_with(StatusCode::TOO_MANY_REQUESTS, "Too many attempts. Please wait and try again later.", json!({ "ratelimitLimit": limit }));
    }
    let password = password_of(state);
    if password.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Password not set");
    }
    let Some(input) = body.get("password").and_then(|v| v.as_str()) else {
        return err_json(StatusCode::BAD_REQUEST, "Password must be a string");
    };
    if auth::timing_safe_string_equal(input.trim(), password.trim()) {
        Json(json!({ "status": "success", "token": auth::create_server_jwt(&state.jwt_secret.lock().unwrap_or_else(|e| e.into_inner())) })).into_response()
    } else {
        err_json(StatusCode::BAD_REQUEST, "Password incorrect")
    }
}

async fn token_refresh(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: httpx::MaybeConnectInfo,
) -> Response {
    let mut res = token_refresh_inner(&state, &headers, remote.0).await;
    // server.cjs /api/token/refresh: cache-control: no-store on the response
    // itself (both the error and the success paths).
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    res
}

async fn token_refresh_inner(
    state: &AppState,
    headers: &HeaderMap,
    remote: Option<std::net::SocketAddr>,
) -> Response {
    if let Some((_, _)) = auth::rate_limit(state, "refresh", remote, 30, 30_000) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": "Too many refresh attempts. Please try again later." }))).into_response();
    }
    if !auth::is_same_host_browser_request(headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    let session_ok = session_cookie_ok(state, headers);
    let max_age = if session_ok { 7 * 24 * 60 * 60 * 1000 } else { 15 * 60 * 1000 };
    if let Err(fail) = auth::check_auth_with(state, headers, true, Some(max_age)) {
        return auth_resp(fail);
    }
    Json(json!({ "token": auth::create_server_jwt(&state.jwt_secret.lock().unwrap_or_else(|e| e.into_inner())) })).into_response()
}

async fn session_lock_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let id = x_session_id_of(&headers).unwrap_or_default();
    let blocking = state.account_import.is_blocking();
    Json(json!({ "state": if blocking { "stale" } else { state.session_lock.peek(&id) } })).into_response()
}

async fn session_claim(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if state.account_import.is_blocking() {
        return err_json_with(StatusCode::LOCKED, "A RisuAI account import is in progress", json!({ "code": "ACCOUNT_IMPORT_ACTIVE" }));
    }
    let Some(id) = x_session_id_of(&headers) else {
        return err_json(StatusCode::BAD_REQUEST, "Missing session id");
    };
    if !state.session_lock.claim(&id) {
        return err_json(StatusCode::CONFLICT, "Session id already in use");
    }
    let lock = state.session_lock.clone();
    let idle = tokio::task::spawn_blocking(move || lock.when_idle(std::time::Duration::from_secs(10)))
        .await
        .unwrap_or(false);
    if !idle {
        state.session_lock.unclaim(&id);
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Earlier writes are still in progress");
    }
    let _patch_drain = state.patch_lock.lock().await;
    Json(json!({ "ok": true })).into_response()
}

async fn session_post(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: httpx::MaybeConnectInfo,
) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if let Some(client_session_id) = x_session_id_of(&headers) {
        // The page reads its data right after booting, so it registers once
        // accepted writes under way have landed (session-lock.cjs).
        let id = client_session_id.clone();
        let lock = state.session_lock.clone();
        let idle = tokio::task::spawn_blocking(move || {
            lock.register_when_idle(&id, std::time::Duration::from_secs(10))
        })
        .await
        .unwrap_or(false);
        if !idle {
            state.session_lock.register(&client_session_id, true);
        }
    }
    let now = now_ms();
    let expires_at = now + SESSION_LIFETIME_MS;
    let existing = auth::parse_session_cookie(&headers).filter(|token| {
        state.sessions.blocking_entries().into_iter().any(|s| s.token == *token && s.expires_at > now)
    });
    let token = existing.unwrap_or_else(|| crate::state::random_hex(32));
    let sessions = state.sessions.clone();
    let tok_save = token.clone();
    let _ = tokio::task::spawn_blocking(move || {
        sessions.upsert_session(tok_save, expires_at, now, 256);
    })
    .await;
    let forwarded_https = auth::is_loopback_remote(remote.0)
        && headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(|v| v.trim().eq_ignore_ascii_case("https"))
            .unwrap_or(false);
    let secure = state.is_https.load(Ordering::Relaxed) || forwarded_https;
    let mut res = Json(json!({ "ok": true })).into_response();
    auth::set_session_cookie(res.headers_mut(), &token, expires_at, secure);
    res
}

async fn set_password(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: httpx::MaybeConnectInfo,
    raw: Body,
) -> Response {
    // server.cjs: set_password shares the loginRouteLimiter bucket ("login").
    if let Some((_, limit)) = auth::rate_limit(&state, "login", remote.0, 10, 30_000) {
        return err_json_with(StatusCode::TOO_MANY_REQUESTS, "Too many attempts. Please wait and try again later.", json!({ "ratelimitLimit": limit }));
    }
    let body = match lenient_json(&headers, raw).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let password = password_of(&state);
    if !password.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "already set");
    }
    // server.cjs 4617-4639: enrollment requires the boot-time one-time code.
    let setup_ok = {
        let guard = state.setup_code.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some((expected, expires_at)) => {
                now_ms() < *expires_at
                    && body
                        .get("setupCode")
                        .and_then(|v| v.as_str())
                        .map(|given| auth::timing_safe_string_equal(given, expected))
                        .unwrap_or(false)
            }
            None => false,
        }
    };
    if !setup_ok {
        return err_json(StatusCode::FORBIDDEN, "Invalid or expired setup code. Restart the server to generate a new code.");
    }
    let raw_pw = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
    if raw_pw.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Invalid password");
    }
    let path = state.save_dir.join("__password");
    match crate::state::write_private_file_new(&path, raw_pw.as_bytes()) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return err_json(StatusCode::CONFLICT, "Password already set");
        }
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
    *state.client_password.lock().unwrap_or_else(|e| e.into_inner()) = Some(raw_pw.to_string());
    *state.setup_code.lock().unwrap_or_else(|e| e.into_inner()) = None;
    Json(json!({ "status": "success" })).into_response()
}

async fn crypto_route(State(_state): State<Arc<AppState>>, body: Json<Value>) -> Response {
    let Some(data) = body.get("data").and_then(|v| v.as_str()) else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid input");
    };
    if data.len() > 1024 * 1024 {
        return err_json(StatusCode::PAYLOAD_TOO_LARGE, "Input too large");
    }
    httpx::text_response(StatusCode::OK, &sha256_hex(data.as_bytes()))
}

fn b64url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

async fn google_token_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let scope = body
        .get("scope")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("https://www.googleapis.com/auth/cloud-platform");
    let Some(sa_json) = body.get("serviceAccountJson").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return err_json(StatusCode::BAD_REQUEST, "serviceAccountJson required");
    };
    let Ok(sa) = serde_json::from_str::<Value>(sa_json) else {
        return err_json(StatusCode::BAD_REQUEST, "invalid service account JSON");
    };
    let client_email = sa.get("client_email").and_then(|v| v.as_str());
    let private_key = sa.get("private_key").and_then(|v| v.as_str());
    let kid = sa.get("private_key_id").and_then(|v| v.as_str()).filter(|k| !k.is_empty());
    let token_uri = sa
        .get("token_uri")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("https://oauth2.googleapis.com/token");
    let (Some(client_email), Some(private_key)) = (client_email, private_key) else {
        return err_json(StatusCode::BAD_REQUEST, "service account missing client_email / private_key");
    };
    if token_uri != "https://oauth2.googleapis.com/token" {
        return err_json(StatusCode::BAD_REQUEST, "unsupported token_uri");
    }
    let now_sec = now_ms() / 1000;
    let mut header_map = json!({ "alg": "RS256", "typ": "JWT" });
    if let Some(kid) = kid {
        header_map.as_object_mut().unwrap().insert("kid".into(), json!(kid));
    }
    let payload = json!({ "iss": client_email, "scope": scope, "aud": token_uri, "iat": now_sec, "exp": now_sec + 3600 });
    let signing_input = format!("{}.{}", b64url(header_map.to_string().as_bytes()), b64url(payload.to_string().as_bytes()));
    let signature = (|| {
        // nodeCrypto.createSign().sign(pem) takes the armored PEM; ring wants DER.
        let der = if private_key.starts_with('-') {
            let body: String = private_key.lines().filter(|l| !l.starts_with('-')).collect();
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, body.as_bytes()).map_err(|_| ())?
        } else {
            private_key.as_bytes().to_vec()
        };
        let key = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|_| ())?;
        let mut out = vec![0u8; key.public().modulus_len()];
        key.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), signing_input.as_bytes(), &mut out)
            .map_err(|_| ())?;
        Ok::<String, ()>(b64url(&out))
    })();
    let Ok(signature) = signature else {
        return err_json(StatusCode::BAD_REQUEST, "failed to sign with the provided private key");
    };
    let assertion = format!("{signing_input}.{signature}");
    let resp = state
        .proxy_http
        .post(token_uri)
        .timeout(std::time::Duration::from_secs(15))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(format!("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}"))
        .send()
        .await;
    let Ok(resp) = resp else {
        return err_json(StatusCode::BAD_GATEWAY, "OAuth token endpoint unreachable");
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_type = resp.headers().get("content-type").cloned().unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let text = resp.text().await.unwrap_or_default();
    let mut out = Response::new(Body::from(text));
    *out.status_mut() = status;
    if !content_type.is_empty() {
        out.headers_mut().insert("content-type", content_type);
    }
    // server.cjs: an access token must never be cached by the browser/proxies.
    out.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    out
}

// ── Asset serving ────────────────────────────────────────────────────────────

const ALLOWED_ASSET_KEY_PREFIXES: &[&str] = &["assets/", "inlay/", "inlay_thumb/", "remotes/"];

fn resolve_asset_payload(_state: &AppState, key: &str, raw: &[u8]) -> (Vec<u8>, String) {
    if key.starts_with("inlay/") {
        if let Ok(parsed) = serde_json::from_slice::<Value>(raw) {
            let ext = inlay::normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()).unwrap_or(""));
            let mime = inlay::asset_ext_mime(&ext).unwrap_or("application/octet-stream");
            let buffer = inlay::decode_data_uri(parsed.get("data").and_then(|v| v.as_str()).unwrap_or("")).map(|(b, _)| b);
            return (buffer.unwrap_or_else(|| raw.to_vec()), mime.to_string());
        }
    }
    let ext = key.rsplit('.').next().unwrap_or("");
    let mime = inlay::asset_ext_mime(ext).unwrap_or_else(|| inlay::detect_mime(raw));
    (raw.to_vec(), mime.to_string())
}

fn cached_headers(etag: &str) -> Response {
    // server.cjs asset 304 fast path: NOT_MODIFIED with the immutable cache
    // profile — never 200/no-store.
    let mut res = Response::new(Body::from(""));
    *res.status_mut() = StatusCode::NOT_MODIFIED;
    res.headers_mut().insert("cache-control", HeaderValue::from_static("private, max-age=31536000, immutable"));
    res.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    if let Ok(v) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        res.headers_mut().insert("etag", v);
    }
    res
}

async fn asset_handler(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(hex_key): Path<String>) -> Response {
    let none_store = || {
        let mut res = Response::new(Body::from(""));
        *res.status_mut() = StatusCode::NOT_FOUND;
        res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        res
    };
    // sessionAuthMiddleware: the session cookie alone must carry the request.
    if !session_cookie_ok(&state, &headers) {
        let mut res = Response::new(Body::from(""));
        *res.status_mut() = StatusCode::UNAUTHORIZED;
        return res;
    }
    if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        let mut res = Response::new(Body::from(""));
        *res.status_mut() = StatusCode::FORBIDDEN;
        res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        return res;
    }
    if !httpx::is_hex(&hex_key) {
        let mut res = Response::new(Body::from(""));
        *res.status_mut() = StatusCode::BAD_REQUEST;
        res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        return res;
    }
    let Some(key) = httpx::hex_to_string(&hex_key) else { return none_store() };
    if !ALLOWED_ASSET_KEY_PREFIXES.iter().any(|prefix| key.starts_with(prefix)) {
        let mut res = err_json_with(StatusCode::FORBIDDEN, "Forbidden asset key", json!({}));
        res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        return res;
    }
    let if_none = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(str::to_string);
    if let Some(id) = key.strip_prefix("inlay/") {
        if let Some(resp) = inlay_path_change_gate(&state) {
            return resp;
        }
        let inlay_dir = state.inlay_dir();
        let id = id.to_string();
        let file = tokio::task::spawn_blocking(move || inlay::read_inlay_file(&inlay_dir, &id)).await.ok().flatten();
        let Some(file) = file else { return none_store() };
        let etag = file.mtime_ms.to_string();
        // Node compares the quoted ETag (server.cjs:4437-4438).
        if if_none.as_deref() == Some(format!("\"{etag}\"").as_str()) {
            return cached_headers(&etag);
        }
        let mut res = Response::new(Body::from(file.buffer));
        res.headers_mut().insert("content-type", HeaderValue::from_str(&httpx::safe_asset_mime(file.mime)).unwrap());
        res.headers_mut().insert("cache-control", HeaderValue::from_static("private, max-age=31536000, immutable"));
        res.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
        res.headers_mut().insert("content-security-policy", HeaderValue::from_static("default-src 'none'; sandbox"));
        if let Ok(v) = HeaderValue::from_str(&format!("\"{etag}\"")) {
            res.headers_mut().insert("etag", v);
        }
        return res;
    }
    if let Some(id) = key.strip_prefix("inlay_thumb/") {
        if let Some(resp) = inlay_path_change_gate(&state) {
            return resp;
        }
        let id = id.to_string();
        let inlay_dir = state.inlay_dir();
        let inlay_dir_check = inlay_dir.clone();
        let id_check = id.clone();
        let pre = tokio::task::spawn_blocking(move || {
            let sidecar = inlay::read_inlay_sidecar(&inlay_dir_check, &id_check)?;
            if sidecar.r#type != "image"
                || !matches!(sidecar.ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
            {
                return None;
            }
            let path = inlay::resolve_inlay_file_path(&inlay_dir_check, &id_check)?;
            Some(format!("thumb-{}", stat_mtime_ms(&path).unwrap_or(0.0) as u64))
        })
        .await
        .ok()
        .flatten();
        let Some(etag) = pre else { return none_store() };
        if if_none.as_deref() == Some(format!("\"{etag}\"").as_str()) {
            return cached_headers(&etag);
        }
        let Ok(_thumb_permit) = state.inlay_thumb_semaphore.clone().acquire_owned().await else {
            return err_json(StatusCode::SERVICE_UNAVAILABLE, "Server shutting down");
        };
        let built = tokio::task::spawn_blocking(move || inlay::ensure_inlay_thumb(&inlay_dir, &id, 320))
            .await
            .ok()
            .flatten();
        if let Some((thumb, _)) = built {
            let mut res = Response::new(Body::from(thumb));
            res.headers_mut().insert("content-type", HeaderValue::from_static("image/webp"));
            res.headers_mut().insert("cache-control", HeaderValue::from_static("private, max-age=31536000, immutable"));
            res.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
            res.headers_mut().insert("content-security-policy", HeaderValue::from_static("default-src 'none'; sandbox"));
            if let Ok(v) = HeaderValue::from_str(&format!("\"{etag}\"")) {
                res.headers_mut().insert("etag", v);
            }
            return res;
        }
        return none_store();
    }
    enum AssetLookup {
        NotModified(String),
        Payload { binary: Vec<u8>, content_type: String, etag: String },
    }
    let state2 = state.clone();
    let if_none_bg = if_none.clone();
    let resolved = tokio::task::spawn_blocking(move || -> Option<AssetLookup> {
        let updated_at = state2.db.kv_get_updated_at(&key)?;
        let etag = updated_at.to_string();
        if if_none_bg.as_deref() == Some(format!("\"{etag}\"").as_str()) {
            return Some(AssetLookup::NotModified(etag));
        }
        let data = state2.db.kv_get(&key)?;
        let (binary, content_type) = resolve_asset_payload(&state2, &key, &data);
        Some(AssetLookup::Payload { binary, content_type, etag })
    })
    .await
    .ok()
    .flatten();
    match resolved {
        None => none_store(),
        Some(AssetLookup::NotModified(etag)) => cached_headers(&etag),
        Some(AssetLookup::Payload { binary, content_type, etag }) => {
            let mut res = Response::new(Body::from(binary));
            res.headers_mut().insert("content-type", HeaderValue::from_str(&httpx::safe_asset_mime(&content_type)).unwrap());
            res.headers_mut().insert("cache-control", HeaderValue::from_static("private, max-age=31536000, immutable"));
            res.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
            res.headers_mut().insert("content-security-policy", HeaderValue::from_static("default-src 'none'; sandbox"));
            if let Ok(v) = HeaderValue::from_str(&format!("\"{etag}\"")) {
                res.headers_mut().insert("etag", v);
            }
            res
        }
    }
}
// ── KV read / write / patch / flush / remove / list ──────────────────────────

async fn read_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let Some(file_path) = httpx::normalize_file_path_header(headers.get("file-path").and_then(|v| v.to_str().ok())) else {
        return err_json(StatusCode::BAD_REQUEST, "File path required");
    };
    if !httpx::is_hex(&file_path) {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    }
    let Some(key) = httpx::hex_to_string(&file_path) else {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    };
    if is_internal_secret_kv_key(&key) {
        return err_json(StatusCode::FORBIDDEN, "Forbidden key");
    }
    let if_none_match = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(str::to_string);
    if key == DB_BLOB_KEY {
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        let outcome = tokio::task::spawn_blocking(move || -> Result<Option<(Vec<u8>, String, bool)>, String> {
            // server.cjs read route flushes pending persists before decoding.
            flush_pending_db_unlocked(&state2)?;
            load_db_cache_if_missing(&state2)?;
            let Some(view) = state2.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.clone() else {
                return Ok(None);
            };
            let cached_etag = state2.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(etag) = &cached_etag {
                if if_none_match.as_deref() == Some(etag.as_str()) {
                    return Ok(Some((Vec::new(), etag.clone(), true)));
                }
            }
            let value = encode_risu_save_legacy(&view);
            let etag = cached_etag.unwrap_or_else(|| {
                let computed = md5_hex(&value);
                *state2.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(computed.clone());
                computed
            });
            if if_none_match.as_deref() == Some(etag.as_str()) {
                return Ok(Some((Vec::new(), etag, true)));
            }
            Ok(Some((value, etag, false)))
        })
        .await;
        return match outcome {
            Ok(Ok(None)) => Response::new(Body::from("")),
            Ok(Ok(Some((_, _, true)))) => StatusCode::NOT_MODIFIED.into_response(),
            Ok(Ok(Some((value, etag, false)))) => {
                let mut res = Response::new(Body::from(value));
                if let Ok(v) = HeaderValue::from_str(&etag) {
                    res.headers_mut().insert("x-db-etag", v);
                }
                res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
                res
            }
            Ok(Err(fail)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail),
            Err(err) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        };
    }
    if key.starts_with("inlay/") || key.starts_with("inlay_info/") {
        if let Some(resp) = inlay_path_change_gate(&state) {
            return resp;
        }
    }
    let state2 = state.clone();
    let value = tokio::task::spawn_blocking(move || {
        if key.starts_with("inlay/") {
            let inlay_dir = state2.inlay_dir();
            inlay::read_inlay_asset_payload(&state2.db, &inlay_dir, key.strip_prefix("inlay/").unwrap())
                .or_else(|| state2.db.kv_get(&key))
        } else if key.starts_with("inlay_info/") {
            let inlay_dir = state2.inlay_dir();
            inlay::read_inlay_info_payload(&state2.db, &inlay_dir, key.strip_prefix("inlay_info/").unwrap())
                .or_else(|| state2.db.kv_get(&key))
        } else {
            state2.db.kv_get(&key)
        }
    })
    .await
    .ok()
    .flatten();
    let Some(value) = value else { return Response::new(Body::from("")) };
    let mut res = Response::new(Body::from(value));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
    res
}

async fn write_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let Some(file_path) = httpx::normalize_file_path_header(headers.get("file-path").and_then(|v| v.to_str().ok())) else {
        return err_json(StatusCode::BAD_REQUEST, "File path required");
    };
    if !httpx::is_hex(&file_path) {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    }
    let Some(key) = httpx::hex_to_string(&file_path) else {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    };
    if is_internal_reserved_key(&key) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid key prefix");
    }
    // Secret KV mirrors (jwtSecret/clientPassword) must never be writable —
    // an attacker write would poison the mirrored auth secret.
    if is_internal_secret_kv_key(&key) {
        return err_json(StatusCode::FORBIDDEN, "Forbidden key");
    }
    // database.bin is a raw binary save (server.cjs express.raw 2gb); every
    // other key stays on the JSON cap.
    let write_limit = if key == DB_BLOB_KEY { httpx::RAW_LIMIT } else { httpx::JSON_LIMIT };
    let content = match read_body_limited(&headers, body, write_limit).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    if key.starts_with("inlay/") {
        let id = key.strip_prefix("inlay/").unwrap().to_string();
        if !inlay::is_safe_inlay_id(&id) {
            return err_json(StatusCode::BAD_REQUEST, "Invalid inlay id");
        }
        let state2 = state.clone();
        return tokio::task::spawn_blocking(move || {
            if let Some(resp) = import_gate(&state2) {
                return resp;
            }
            let parsed: Value = serde_json::from_slice(&content).unwrap_or(json!({}));
            let info_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("image").to_string();
            let ext = inlay::normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()).unwrap_or("bin"));
            let buffer = if info_type == "signature" {
                parsed.get("data").and_then(|v| v.as_str()).unwrap_or("").as_bytes().to_vec()
            } else {
                let Some((buf, _)) = parsed.get("data").and_then(|v| v.as_str()).and_then(inlay::decode_data_uri) else {
                    return err_json(StatusCode::BAD_REQUEST, "Invalid inlay data URI");
                };
                buf
            };
            let info = json!({
                "ext": ext,
                "name": parsed.get("name").and_then(|v| v.as_str()).unwrap_or(&id),
                "type": info_type,
                "height": parsed.get("height"),
                "width": parsed.get("width"),
            });
            let inlay_dir = state2.inlay_dir();
            if inlay::write_inlay_file(&inlay_dir, &id, &ext, &buffer, Some(&info)).is_err() {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write inlay file");
            }
            let _ = state2.db.kv_del(&key);
            let _ = state2.db.kv_del(&format!("inlay_thumb/{id}"));
            let _ = state2.db.kv_del(&format!("inlay_info/{id}"));
            Json(json!({ "success": true })).into_response()
        })
        .await
        .unwrap_or_else(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()));
    }
    if key.starts_with("inlay_info/") {
        let id = key.strip_prefix("inlay_info/").unwrap().to_string();
        if !inlay::is_safe_inlay_id(&id) {
            return err_json(StatusCode::BAD_REQUEST, "Invalid inlay id");
        }
        let state2 = state.clone();
        return tokio::task::spawn_blocking(move || {
            if let Some(resp) = import_gate(&state2) {
                return resp;
            }
            let Ok(parsed) = serde_json::from_slice::<Value>(&content) else {
                return err_json(StatusCode::BAD_REQUEST, "Invalid inlay info payload");
            };
            let inlay_dir = state2.inlay_dir();
            if inlay::write_inlay_sidecar(&inlay_dir, &id, &parsed).is_err() {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write inlay metadata");
            }
            let _ = state2.db.kv_del(&key);
            Json(json!({ "success": true })).into_response()
        })
        .await
        .unwrap_or_else(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()));
    }
    if key == DB_BLOB_KEY {
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let if_match = headers.get("x-if-match").and_then(|v| v.to_str().ok()).map(str::to_string);
        let state2 = state.clone();
        return tokio::task::spawn_blocking(move || {
            let current_etag = state2.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if if_match.is_some() && current_etag.is_none() {
                let _ = load_db_cache_if_missing(&state2);
                let etag = db_cache_view(&state2).map(|view| compute_db_etag(&state2, &view));
                *state2.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = etag;
            }
            let current_etag = state2
                .db_etag
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .or_else(|| db_cache_view(&state2).map(|view| compute_db_etag(&state2, &view)));
            if let (Some(if_match), Some(current)) = (if_match.as_deref(), &current_etag) {
                if if_match != current {
                    return err_json_with(StatusCode::CONFLICT, "ETag mismatch - concurrent modification detected", json!({ "currentEtag": current }));
                }
            }
            let Ok(incoming) = decode_risu_save(&content) else {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Database merge failed" }))).into_response();
            };
            let incoming = normalize_json(&incoming);
            if !incoming.is_object() {
                return err_json(StatusCode::BAD_REQUEST, "Invalid database payload");
            }
            if !load_db_cache_if_missing(&state2).unwrap_or(false) {
                // server.cjs: cold cache with no blob starts from an empty db.
                let mut cache = state2.db_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.set_db(json!({}));
                cache.loaded = true;
            }
            let current = db_cache_view(&state2).unwrap();
            if let Some(conflict) = find_archive_conflicts(Some(&current), &incoming, None, Some(&state2.db), Some(&state2.chat_store)) {
                return err_json_with(StatusCode::CONFLICT, &format!("Write rejected: {conflict}"), json!({ "code": "ARCHIVE_GUARD_REJECTED", "currentEtag": current_etag }));
            }
            let losses = manifests::find_asset_manifest_loss_owners(&current, &incoming);
            if !losses.is_empty() {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Write aborted: asset manifest integrity check failed" }))).into_response();
            }
            let mut full_db = hydrate_for_disk(&state2, &incoming);
            let restore = restore_unmerged_archived_chats(&state2, &full_db);
            full_db = restore.db;
            if !crate::archive::find_stub_flag_loss_chats(&full_db).is_empty() {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Write aborted: chat data integrity check failed" }))).into_response();
            }
            if let Ok(report) = PluginStorage::migrate_from_db(&state2.db, &full_db, true) {
                if report.migrated {
                    if let Some(obj) = full_db.as_object_mut() {
                        obj.insert("pluginCustomStorage".into(), json!({}));
                    }
                }
            }
            let merged = encode_risu_save_legacy(&full_db);
            if state2.db.kv_set(DB_BLOB_KEY, &merged).is_err() {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Database merge failed" }))).into_response();
            }
            // Re-init the chat store only once the blob is on disk, so a
            // failed write cannot leave memory ahead of disk.
            let mut mutable = full_db.clone();
            state2.chat_store.init_from_disk(&mut mutable);
            let persisted_view = normalize_json(&strip_for_client(&state2, &full_db, true));
            let persisted_etag = compute_db_etag(&state2, &persisted_view);
            let persisted_hash = calculate_hash(&persisted_view);
            let diagnostics = database_hash_diagnostics(&persisted_view);
            let persisted_arc = Arc::new(persisted_view);
            *state2.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(persisted_etag.clone());
            {
                let mut cache = state2.db_cache.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(handle) = cache.persisting.take() {
                    handle.abort();
                }
                cache.set_db_arc(persisted_arc);
                cache.etag = persisted_etag.clone();
                cache.persist_queued = false;
                cache.last_persist_failure = None;
                cache.write_seq = cache.write_seq.wrapping_add(1);
                cache.persisted_seq = cache.write_seq;
            }
            // server.cjs (f7bad32ab): a failed snapshot surfaces as 500 so the
            // cooldown is not advanced and the next write retries it.
            if let Err(err) = state2.db.create_backup_and_rotate(false) {
                eprintln!("[Write] Backup rotation failed after DB save: {err}");
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Backup snapshot failed");
            }
            Json(json!({
                "success": true,
                "etag": persisted_etag,
                "keyHashes": diagnostics.0,
                "characterHashes": diagnostics.1,
                "duplicateCharIds": diagnostics.2,
                "serverHash": format!("{:x}", persisted_hash),
            }))
            .into_response()
        })
        .await
        .unwrap_or_else(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()));
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        if let Some(resp) = import_gate(&state2) {
            return Err(resp);
        }
        state2.db.kv_set(&key, &content).map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Failed to write database entry"))
    })
    .await
    {
        Ok(Ok(())) => Json(json!({ "success": true })).into_response(),
        Ok(Err(resp)) => resp,
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

fn find_chat_internal_field_ops(patch: &Value) -> Vec<Value> {
    let Ok(re) = regex::Regex::new(CHAT_FIELD_PATH_RE) else { return Vec::new() };
    let Some(ops) = patch.as_array() else { return Vec::new() };
    let mut violations = Vec::new();
    for op in ops {
        let Some(path) = op.get("path").and_then(|v| v.as_str()) else { continue };
        let from = op.get("from").and_then(|v| v.as_str());
        let field_match = re
            .captures(path)
            .map(|c| c[1].to_string())
            .or_else(|| from.and_then(|f| re.captures(f).map(|c| c[1].to_string())));
        let op_type = op.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let Some(field) = field_match else { continue };
        if !ALLOWED_CHAT_OP_TYPES.contains(&op_type) {
            violations.push(json!({ "op": op_type, "path": path, "field": field, "reason": "disallowed op type on chat field" }));
            continue;
        }
        if re.captures(path).is_some() && field == "_stub" {
            if op_type == "remove" {
                violations.push(json!({ "op": op_type, "path": path, "field": field, "reason": "remove _stub" }));
            } else if op.get("value") != Some(&json!(true)) {
                violations.push(json!({ "op": op_type, "path": path, "field": field, "reason": "non-true _stub value" }));
            }
        }
    }
    violations
}

struct PluginPartition {
    kv_ops: Vec<Value>,
    rejected: Vec<Value>,
    rest: Vec<Value>,
}

fn partition_plugin_storage_ops(patch: &Value) -> PluginPartition {
    let in_subtree = |p: &str| p == PLUGIN_STORAGE_POINTER || p.starts_with(&(PLUGIN_STORAGE_POINTER.to_string() + "/"));
    let mut out = PluginPartition { kv_ops: Vec::new(), rejected: Vec::new(), rest: Vec::new() };
    for op in patch.as_array().unwrap_or(&Vec::new()) {
        let path = op.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let from = op.get("from").and_then(|v| v.as_str()).unwrap_or("");
        if !in_subtree(path) && !in_subtree(from) {
            out.rest.push(op.clone());
            continue;
        }
        let tail = path.strip_prefix(PLUGIN_STORAGE_POINTER).map(|t| t.trim_start_matches('/').to_string()).unwrap_or_default();
        let direct_child = path.starts_with(&(PLUGIN_STORAGE_POINTER.to_string() + "/")) && !tail.contains('/');
        let op_type = op.get("op").and_then(|v| v.as_str()).unwrap_or("");
        if direct_child && ["add", "replace", "remove"].contains(&op_type) && from.is_empty() {
            out.kv_ops.push(json!({ "op": op_type, "key": crate::hash::decode_pointer_segment(&tail), "value": op.get("value").cloned().unwrap_or(Value::Null) }));
        } else {
            out.rejected.push(op.clone());
        }
    }
    out
}

fn apply_plugin_kv_ops(state: &AppState, kv_ops: &[Value]) -> Result<(), String> {
    if kv_ops.is_empty() {
        return Ok(());
    }
    let ops: Vec<PluginKvOp> = kv_ops
        .iter()
        .map(|kv_op| {
            let key = kv_op.get("key").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if kv_op.get("op").and_then(|v| v.as_str()) == Some("remove") {
                PluginKvOp::Remove(key)
            } else {
                PluginKvOp::Set(key, kv_op.get("value").cloned().unwrap_or(Value::Null))
            }
        })
        .collect();
    PluginStorage::apply_ops(&state.db, &ops).map_err(|e| e.to_string())
}

async fn patch_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    // server.cjs patchStartedAt: every stage timing the client's save
    // dashboard reads (saveMetrics.ts PatchServerTimings) is relative to this.
    let patch_started = std::time::Instant::now();
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let Some(file_path) = httpx::normalize_file_path_header(headers.get("file-path").and_then(|v| v.to_str().ok())) else {
        return err_json(StatusCode::BAD_REQUEST, "File path, patch, and expected hash required");
    };
    if !httpx::is_hex(&file_path) {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    }
    let Some(decoded_key) = httpx::hex_to_string(&file_path) else {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    };
    if is_internal_secret_kv_key(&decoded_key) {
        return err_json(StatusCode::FORBIDDEN, "Forbidden key");
    }
    if decoded_key != DB_BLOB_KEY && is_bulk_reserved_key(&decoded_key) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid key prefix");
    }
    let content = match read_body_limited(&headers, body, httpx::JSON_LIMIT).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    let body_json: Value = serde_json::from_slice(&content).unwrap_or(Value::Null);
    let patch = body_json.get("patch").cloned().filter(|p| !p.is_null());
    let expected_hash = body_json.get("expectedHash").and_then(|v| v.as_str()).unwrap_or("");
    let Some(patch) = patch else {
        return err_json(StatusCode::BAD_REQUEST, "File path, patch, and expected hash required");
    };
    if expected_hash.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "File path, patch, and expected hash required");
    }
    let is_db = decoded_key == DB_BLOB_KEY;
    // server.cjs queueStorageOperation: every /api/patch serializes behind the
    // storage queue. Nothing inside patch_route re-locks patch_lock (only
    // backups.rs's account-import swap does), so holding it here cannot deadlock.
    let _patch_guard = state.patch_lock.lock().await;
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let queue_ms = patch_started.elapsed().as_millis() as u64;
    let current: Arc<Value> = if is_db {
        let loaded = match load_db_cache_if_missing(&state) {
            Ok(loaded) => loaded,
            Err(fail) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail),
        };
        if !loaded {
            state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).set_db(json!({}));
        }
        db_cache_view(&state).unwrap_or_else(|| Arc::new(json!({})))
    } else {
        // Non-DB patch keys must never read or mutate the live database cache.
        let non_db = match state.db.kv_get(&decoded_key) {
            Some(raw) => decode_risu_save(&raw)
                .ok()
                .or_else(|| serde_json::from_slice(&raw).ok())
                .map(|v| normalize_json(&v))
                .unwrap_or_else(|| json!({})),
            None => json!({}),
        };
        Arc::new(non_db)
    };
    let partition = if is_db {
        partition_plugin_storage_ops(&patch)
    } else {
        PluginPartition {
            kv_ops: Vec::new(),
            rejected: Vec::new(),
            rest: patch.as_array().cloned().unwrap_or_default(),
        }
    };
    if is_db {
        let chat_ops = find_chat_internal_field_ops(&patch);
        if !chat_ops.is_empty() {
            let etag = compute_db_etag(&state, &current);
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
            return err_json_with(
                StatusCode::CONFLICT,
                "Patch rejected: chat-internal field ops not allowed for lazy-loaded chats",
                json!({ "code": "CHAT_GUARD_REJECTED", "chatGuardRejected": true, "currentEtag": etag }),
            );
        }
        if !partition.rejected.is_empty() {
            let etag = compute_db_etag(&state, &current);
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
            return err_json_with(
                StatusCode::CONFLICT,
                "Patch rejected: unsupported op on pluginCustomStorage",
                json!({ "code": "PLUGIN_STORAGE_OPS_REJECTED", "currentEtag": etag }),
            );
        }
    }
    // server.cjs: the DB part is partitioned off first, then the hash is
    // checked — an all-plugin-op (or empty) patch still has to match it.
    let rest = if is_db {
        Value::Array(partition.rest.clone())
    } else {
        patch.clone()
    };
    let hash_started = std::time::Instant::now();
    let server_hash = if is_db {
        let gen = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).gen;
        let mut cache = state.patch_cache.lock().await;
        format!("{:x}", cache.hash(&current, gen))
    } else {
        format!("{:x}", calculate_hash(&current))
    };
    let hash_ms = hash_started.elapsed().as_millis() as u64;
    if expected_hash != server_hash {
        let (key_hashes, character_hashes, duplicate_ids) = if is_db {
            database_hash_diagnostics(&current)
        } else {
            (Map::new(), Value::Null, Vec::new())
        };
        let etag = if is_db {
            let etag = compute_db_etag(&state, &current);
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
            json!(etag)
        } else {
            Value::Null
        };
        return err_json_with(
            StatusCode::CONFLICT,
            "Hash mismatch - data out of sync",
            json!({ "code": "HASH_MISMATCH", "currentEtag": etag, "serverHash": server_hash, "keyHashes": key_hashes, "characterHashes": character_hashes, "duplicateCharIds": duplicate_ids }),
        );
    }
    // Nothing to apply: the client already matches the server.
    if rest.as_array().map(|a| a.is_empty()).unwrap_or(false) {
        if is_db {
            if let Err(err) = apply_plugin_kv_ops(&state, &partition.kv_ops) {
                record_persist_failure(&state, err.clone(), None, "patch:plugin-storage");
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &err);
            }
        }
        let etag_started = std::time::Instant::now();
        let etag = if is_db {
            let etag = if partition.kv_ops.is_empty() {
                state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
            } else {
                compute_db_etag(&state, &current)
            };
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
            json!(etag)
        } else {
            Value::Null
        };
        let etag_ms = etag_started.elapsed().as_millis() as u64;
        let mut timings = json!({
            "queueMs": queue_ms,
            "hashMs": hash_ms,
            "etagMs": etag_ms,
            "totalMs": patch_started.elapsed().as_millis() as u64,
        });
        let last_persist_ms = state.last_db_persist_ms.load(Ordering::Relaxed);
        if last_persist_ms >= 0 {
            timings["lastPersistMs"] = json!(last_persist_ms);
        }
        let persist_warning = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).last_persist_failure.clone();
        let mut resp = json!({ "success": true, "appliedOperations": partition.kv_ops.len(), "etag": etag, "timings": timings });
        if let Some(warning) = persist_warning {
            resp["persistWarning"] = json!(warning);
        }
        return Json(resp).into_response();
    }
    let apply_started = std::time::Instant::now();
    let snapshot = if is_db { clone_patch_snapshot(&current, &rest) } else { (*current).clone() };
    let (applied, applied_count) = match apply_patch(snapshot, &rest) {
        Ok(result) => result,
        Err(err) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Patch application failed: {}", err.message)),
    };
    let valid_root = applied.is_object() || (!is_db && applied.is_array());
    if !valid_root {
        return err_json(StatusCode::BAD_REQUEST, "Patch must leave the document as an object");
    }
    let next = applied;
    if is_db {
        let losses = manifests::find_asset_manifest_loss_owners(&current, &next);
        if !losses.is_empty() {
            let etag = compute_db_etag(&state, &current);
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
            return err_json_with(
                StatusCode::CONFLICT,
                "Patch rejected: owner would lose its asset manifest without an inline asset list",
                json!({ "code": "ASSET_MANIFEST_GUARD_REJECTED", "assetManifestGuardRejected": true, "currentEtag": etag }),
            );
        }
        if let Some(conflict) = find_archive_conflicts(Some(&current), &next, Some(&rest), Some(&state.db), Some(&state.chat_store)) {
            let etag = compute_db_etag(&state, &current);
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
            return err_json_with(StatusCode::CONFLICT, &format!("Patch rejected: {conflict}"), json!({ "code": "ARCHIVE_GUARD_REJECTED", "currentEtag": etag }));
        }
        // Apply plugin KV ops atomically BEFORE updating in-memory caches/ETag so an
        // error leaves db_cache, patch_cache, db_etag, and schedule_db_persist consistent.
        if let Err(err) = apply_plugin_kv_ops(&state, &partition.kv_ops) {
            record_persist_failure(&state, err.clone(), None, "patch:plugin-storage");
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &err);
        }
        let gen = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).gen;
        state.patch_cache.lock().await.update(&current, &next, &rest, gen);
    }
    let etag_started = std::time::Instant::now();
    let etag = if is_db {
        let etag = compute_db_etag(&state, &next);
        state.chat_store.forget_listed_chat_posts(&next);
        let next_arc = Arc::new(next);
        let next_gen = {
            let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.set_db_arc(next_arc);
            cache.gen
        };
        state.patch_cache.lock().await.adopt_gen(next_gen);
        *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
        schedule_db_persist(state.clone(), "patch");
        json!(etag)
    } else {
        let encoded = msgpack::encode(&next);
        if let Err(err) = state.db.kv_set(&decoded_key, &encoded) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
        Value::Null
    };
    let apply_ms = apply_started.elapsed().as_millis() as u64;
    let etag_ms = etag_started.elapsed().as_millis() as u64;
    let mut timings = json!({
        "queueMs": queue_ms,
        "hashMs": hash_ms,
        "applyMs": apply_ms,
        "etagMs": etag_ms,
        "totalMs": patch_started.elapsed().as_millis() as u64,
    });
    let last_persist_ms = state.last_db_persist_ms.load(Ordering::Relaxed);
    if last_persist_ms >= 0 {
        timings["lastPersistMs"] = json!(last_persist_ms);
    }
    let persist_warning = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).last_persist_failure.clone();
    let mut resp = json!({ "success": true, "appliedOperations": applied_count, "etag": etag, "timings": timings });
    if let Some(warning) = persist_warning {
        resp["persistWarning"] = json!(warning);
    }
    Json(resp).into_response()
}

async fn db_flush_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !session_cookie_ok(&state, &headers) && auth::check_auth(&state, &headers, false).is_err() {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    // server.cjs 5142-5145: keepalive flush must not be forged cross-origin.
    if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let _patch_guard = state.patch_lock.lock().await;
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
        flush_pending_db_unlocked(&state2)?;
        Ok(state2.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone())
    })
    .await
    {
        Ok(Ok(etag)) => Json(json!({ "success": true, "etag": etag })).into_response(),
        Ok(Err(fail)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn remove_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let Some(file_path) = httpx::normalize_file_path_header(headers.get("file-path").and_then(|v| v.to_str().ok())) else {
        return err_json(StatusCode::BAD_REQUEST, "File path required");
    };
    if !httpx::is_hex(&file_path) {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    }
    let Some(key) = httpx::hex_to_string(&file_path) else {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    };
    if is_internal_reserved_key(&key) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid key prefix");
    }
    // Mirrored auth secrets must never be removable via client KV endpoints.
    if is_internal_secret_kv_key(&key) {
        return err_json(StatusCode::FORBIDDEN, "Forbidden key");
    }
    if key.starts_with("assets/") || key.starts_with("remotes/") {
        return err_json(StatusCode::CONFLICT, "asset removal must go through server-side cleanup");
    }
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        match tokio::task::spawn_blocking(move || {
            if key == DB_BLOB_KEY {
                invalidate_db_cache(&state2);
            }
            if let Some(id) = key.strip_prefix("inlay/") {
                let inlay_dir = state2.inlay_dir();
                inlay::delete_inlay_file(&inlay_dir, id);
                let _ = state2.db.kv_del(&key);
                let _ = state2.db.kv_del(&format!("inlay_thumb/{id}"));
                let _ = state2.db.kv_del(&format!("inlay_info/{id}"));
                return;
            }
            if let Some(id) = key.strip_prefix("inlay_info/") {
                let inlay_dir = state2.inlay_dir();
                if let Some(sidecar) = inlay::inlay_sidecar_path(&inlay_dir, id) {
                    let _ = std::fs::remove_file(sidecar);
                }
            }
            if is_snapshot_key(&key) {
                let _ = state2.db.delete_snapshot(&key);
                return;
            }
            let _ = state2.db.kv_del(&key);
        })
        .await
        {
            Ok(()) => Json(json!({ "success": true })).into_response(),
            Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn list_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let key_prefix = headers.get("key-prefix").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if key_prefix == "inlay/" {
        if let Some(resp) = inlay_path_change_gate(&state) {
            return resp;
        }
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        if key_prefix == "inlay/" {
            let inlay_dir = state2.inlay_dir();
            let mut keys: Vec<String> = inlay::list_inlay_files(&inlay_dir).into_iter().map(|entry| format!("inlay/{}", entry.id)).collect();
            let mut seen: HashSet<String> = keys.iter().cloned().collect();
            for key in state2.db.kv_list("inlay/").unwrap_or_default() {
                if seen.insert(key.clone()) {
                    keys.push(key);
                }
            }
            keys
        } else {
            state2
                .db
                .kv_list(&key_prefix)
                .unwrap_or_default()
                .into_iter()
                .filter(|k| !is_internal_secret_kv_key(k))
                .collect()
        }
    })
    .await
    {
        Ok(data) => Json(json!({ "success": true, "content": data })).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

// ── Server logs ──────────────────────────────────────────────────────────────

async fn logs_post_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let content = match read_body_limited(&headers, body, httpx::JSON_LIMIT).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let parsed: Value = serde_json::from_slice(&content).unwrap_or(Value::Null);
        let entries: Vec<Value> = if let Some(array) = parsed.as_array() {
            array.clone()
        } else if parsed.is_object() {
            vec![parsed]
        } else {
            Vec::new()
        };
        if entries.is_empty() {
            return Ok(Json(json!({ "success": true, "written": 0 })).into_response());
        }
        if entries.len() > 1000 {
            return Err(err_json(StatusCode::PAYLOAD_TOO_LARGE, "too many entries (max 1000)"));
        }
        let prepared: Vec<Value> = entries
            .into_iter()
            .filter_map(|e| {
                let mut obj = e.as_object()?.clone();
                if !obj.get("message").is_some_and(Value::is_string) {
                    return None;
                }
                obj.insert("origin".into(), json!("client"));
                Some(Value::Object(obj))
            })
            .collect();
        if prepared.is_empty() {
            return Ok(Json(json!({ "success": true, "written": 0 })).into_response());
        }
        let written = state2.log_store.add_log_batch(&prepared).unwrap_or(0);
        Ok(Json(json!({ "success": true, "written": written })).into_response())
    })
    .await
    {
        Ok(Ok(resp)) | Ok(Err(resp)) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn logs_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let q = httpx::query_json(&query);
        let csv = |name: &str| -> Vec<String> {
            q.get(name)
                .and_then(|v| v.as_str())
                .map(|v| v.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect())
                .unwrap_or_default()
        };
        let filter = LogFilter {
            level: q.get("level").and_then(|v| v.as_str()).map(str::to_string),
            origin: q.get("origin").and_then(|v| v.as_str()).map(str::to_string),
            since: query_param_u64(&q, "since"),
            exclude_levels: csv("exclude_levels"),
            exclude_origins: csv("exclude_origins"),
            exclude_background: q.get("exclude_background").and_then(|v| v.as_str()) == Some("1"),
            before_id: query_param_i64(&q, "before_id").or_else(|| query_param_i64(&q, "beforeId")),
            limit: query_param_i64(&q, "limit"),
        };
        let content = logs::query_logs(&state2.log_store, &filter);
        let total = logs::count_logs(&state2.log_store, &filter);
        json!({ "success": true, "content": content, "total": total })
    })
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn logs_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    if let Err(fail) = auth::check_active_session(&state, &headers, opts) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let _ = state2.log_store.clear();
    })
    .await
    {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

// ── Request logs ─────────────────────────────────────────────────────────────

async fn request_logs_post_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let content = match read_body_limited(&headers, body, httpx::JSON_LIMIT).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let parsed: Value = serde_json::from_slice(&content).unwrap_or(Value::Null);
        let entries: Vec<Value> = if let Some(array) = parsed.as_array() { array.clone() } else { vec![parsed] };
        let written = state2.request_log_store.add_batch(&entries).unwrap_or(0);
        json!({ "success": true, "written": written })
    })
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn request_logs_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let q = httpx::query_json(&query);
        let with_bodies = q.get("bodies").and_then(|v| v.as_str()) == Some("1");
        let content = state2.request_log_store.query(&q, with_bodies);
        let total = state2.request_log_store.count(&q);
        json!({ "success": true, "content": content, "total": total })
    })
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn request_logs_usage_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let q = httpx::query_json(&query);
        let mut usage = state2.request_log_store.usage(&q);
        if let Some(map) = usage.as_object_mut() {
            map.insert("dimensions".into(), state2.request_log_store.usage_dimensions());
            map.insert("success".into(), json!(true));
        }
        usage
    })
    .await
    {
        Ok(usage) => Json(usage).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn request_logs_stats_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let mut out = state2.request_log_store.storage_stats();
        if let Some(map) = out.as_object_mut() {
            map.insert("success".into(), json!(true));
        }
        out
    })
    .await
    {
        Ok(out) => Json(out).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn request_logs_get_one_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if id <= 0 {
        return err_json(StatusCode::BAD_REQUEST, "invalid id");
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || state2.request_log_store.get(id)).await {
        Ok(Some(entry)) => Json(json!({ "success": true, "content": entry })).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn request_logs_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    // request-logs.cjs registers DELETE with the activeSession guard: a
    // read-only session must not wipe the logs.
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let _session_guard = _session_guard;
        let _ = state2.request_log_store.clear();
        // Statistics outlive the bodies, so wiping them is opt-in (usage=1).
        if httpx::query_json(&query).get("usage").and_then(|v| v.as_str()) == Some("1") {
            let _ = state2.request_log_store.clear_usage();
        }
    })
    .await
    {
        Ok(()) => Json(json!({ "success": true })).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

// ── Plugin storage ───────────────────────────────────────────────────────────

async fn plugin_storage_index_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let entries: Vec<Value> = PluginStorage::list(&state2.db)
            .into_iter()
            .map(|(key, size)| json!({ "key": key, "size": size }))
            .collect();
        json!({ "entries": entries, "migrated": PluginStorage::is_migrated(&state2.db) })
    })
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn plugin_storage_all_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(64);
    let state2 = state.clone();
    tokio::task::spawn_blocking(move || {
        let (start, end) = crate::db::prefix_range(crate::plugin_storage::PREFIX);
        let mut cursor = start;
        let mut chunk = String::with_capacity(64 * 1024);
        loop {
            let batch: Vec<(String, Vec<u8>)> = state2
                .db
                .with(|c| {
                    let mut stmt = c.prepare_cached(
                        "SELECT key, value FROM kv WHERE key >= ?1 AND key < ?2 ORDER BY key LIMIT 128",
                    )?;
                    let rows = stmt.query_map(rusqlite::params![&cursor, &end], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
                    })?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap_or_default();
            if batch.is_empty() {
                break;
            }
            for (k, raw) in &batch {
                if k == crate::plugin_storage::MIGRATED_MARKER_KEY {
                    continue;
                }
                let decoded_k = crate::plugin_storage::decode_key(k);
                let text = String::from_utf8_lossy(raw);
                if let Ok(line) = serde_json::to_string(&(decoded_k, text.as_ref())) {
                    chunk.push_str(&line);
                    chunk.push('\n');
                }
                if chunk.len() >= 64 * 1024 {
                    let bytes = std::mem::take(&mut chunk).into_bytes();
                    if tx.blocking_send(Ok(bytes::Bytes::from(bytes))).is_err() {
                        return;
                    }
                    chunk = String::with_capacity(64 * 1024);
                }
            }
            let last_key = &batch.last().unwrap().0;
            cursor = format!("{last_key}\0");
        }
        if !chunk.is_empty() {
            let _ = tx.blocking_send(Ok(bytes::Bytes::from(chunk.into_bytes())));
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let mut res = Response::new(Body::from_stream(stream));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson; charset=utf-8"));
    res
}

// ── Asset manifests ──────────────────────────────────────────────────────────

async fn manifests_stats_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    let out = tokio::task::spawn_blocking(move || {
        let runtime = db_cache_cached(&state2).map(|db| manifests::asset_manifest_summary(&db));
        let mut out = state2.manifests.stats();
        if let Some(map) = out.as_object_mut() {
            map.insert("migration".into(), Value::Array(state2.manifests.list_migration_state()));
            map.insert("runtime".into(), runtime.unwrap_or(Value::Null));
            map.insert("success".into(), json!(true));
        }
        out
    })
    .await;
    match out {
        Ok(val) => Json(val).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn manifests_owner_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path((kind, owner_id)): Path<(String, String)>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    let descriptor = tokio::task::spawn_blocking(move || state2.manifests.get_live_descriptor(&kind, &owner_id))
        .await
        .ok()
        .flatten();
    let Some(descriptor) = descriptor else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Asset manifest owner not found" }))).into_response();
    };
    Json(descriptor_to_value(&descriptor)).into_response()
}

fn descriptor_to_value(descriptor: &Descriptor) -> Value {
    json!({
        "id": descriptor.id,
        "version": descriptor.version,
        "count": descriptor.count,
        "sha256": descriptor.sha256,
        "ownerKind": descriptor.owner_kind,
        "ownerId": descriptor.owner_id,
    })
}

async fn manifests_page_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery, Path(manifest_id): Path<String>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    let page = tokio::task::spawn_blocking(move || {
        let q = httpx::query_json(&query);
        let offset = query_param_i64(&q, "offset").unwrap_or(0);
        let limit = query_param_i64(&q, "limit").unwrap_or(200);
        let search = q.get("search").and_then(|v| v.as_str()).unwrap_or("");
        state2.manifests.get_page(&manifest_id, offset, limit, search)
    })
    .await
    .ok()
    .flatten();
    match page {
        Some(page) => {
            let mut res = Json(page).into_response();
            res.headers_mut().insert("cache-control", HeaderValue::from_static("private, max-age=31536000, immutable"));
            res
        }
        None => {
            // server.cjs: a miss is not cacheable, a hit is immutable.
            let mut res = (StatusCode::NOT_FOUND, Json(json!({ "error": "Asset manifest not found" }))).into_response();
            res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
            res
        }
    }
}

async fn manifests_resolve_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let owners: Vec<Value> = body.get("owners").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let names: Vec<String> = body
        .get("names")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).map(str::to_string).collect())
        .unwrap_or_default();
    if owners.len() > 200 || names.len() > 1000 {
        return err_json(StatusCode::PAYLOAD_TOO_LARGE, "Too many asset manifest owners or names");
    }
    // server.cjs: length in UTF-16 units (JS `.length`), rejected as 400.
    if names.iter().any(|n| n.encode_utf16().count() > 512) {
        return err_json(StatusCode::BAD_REQUEST, "Asset name exceeds maximum length");
    }
    // server.cjs: finite numbers are truncated and clamped to [0, 64];
    // anything else keeps the store default.
    let max_distance = body
        .get("maxDistance")
        .and_then(|v| v.as_f64())
        .filter(|f| f.is_finite())
        .map(|f| f.trunc().clamp(0.0, 64.0) as u32)
        .unwrap_or(4);
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || state2.manifests.resolve_names(&owners, &names, max_distance)).await {
        Ok((resolved, fuzzy)) => Json(json!({ "resolved": resolved, "fuzzy": fuzzy })).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn manifests_owner_patch_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path((kind, owner_id)): Path<(String, String)>, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let expected = body.get("expectedManifestId").and_then(|v| v.as_str()).map(str::to_string);
    let operations = body.get("operations").cloned().unwrap_or(Value::Null);
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        let kind2 = kind.clone();
        let owner_id2 = owner_id.clone();
        let blocking_out = tokio::task::spawn_blocking(move || -> Result<(Arc<Value>, Value, Value, Value), Response> {
            // ensureDatabaseCache(): the canonical cache loads (and flushes what the
            // store holds ahead of it) before the owner is looked up.
            if let Err(fail) = load_db_cache_if_missing(&state2) {
                return Err(err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail));
            }
            let current = db_cache_view(&state2).unwrap_or_else(|| Arc::new(json!({})));
            // locateAssetManifestOwner(): the owner must exist in the client view
            // before the SQLite live pointer advances.
            let Some((collection_key, index, descriptor_key, nested)) = locate_asset_manifest_owner(&current, &kind2, &owner_id2) else {
                return Err(err_json(
                    StatusCode::BAD_REQUEST,
                    &format!("Asset manifest owner not found: {kind2}/{owner_id2}"),
                ));
            };
            let descriptor = match state2.manifests.apply_operations(&kind2, &owner_id2, expected.as_deref(), &operations) {
                Ok(descriptor) => descriptor,
                Err(err) => {
                    let message = err.to_string();
                    if message.starts_with("Asset manifest revision conflict") {
                        let live = state2.manifests.get_live_descriptor(&kind2, &owner_id2);
                        let current_json = live.as_ref().map(descriptor_to_value).map(|mut v| {
                            if let Some(map) = v.as_object_mut() {
                                map.insert("ownerKind".into(), json!(kind2));
                                map.insert("ownerId".into(), json!(owner_id2));
                            }
                            v
                        });
                        return Err(err_json_with(
                            StatusCode::CONFLICT,
                            &message,
                            json!({ "current": current_json.unwrap_or(Value::Null) }),
                        ));
                    }
                    return Err(err_json(StatusCode::BAD_REQUEST, &message));
                }
            };
            let enriched = {
                let mut value = descriptor_to_value(&descriptor);
                if let Some(map) = value.as_object_mut() {
                    map.insert("ownerKind".into(), json!(kind2));
                    map.insert("ownerId".into(), json!(owner_id2));
                }
                value
            };
            // replaceCachedAssetManifestDescriptor(): the client view carries the new
            // descriptor, so a stale patch and a stale full write both conflict.
            let Some(next) = replace_cached_asset_manifest_descriptor(&current, &collection_key, index, &descriptor_key, nested, &enriched) else {
                return Err(err_json(
                    StatusCode::BAD_REQUEST,
                    &format!("Asset manifest owner not found in database cache: {kind2}/{owner_id2}"),
                ));
            };
            let patch = json!([{ "op": "replace", "path": format!("/{collection_key}"), "value": next[&collection_key].clone() }]);
            Ok((current, next, patch, enriched))
        })
        .await;
        let (current, next, patch, enriched) = match blocking_out {
            Ok(Ok(ok)) => ok,
            Ok(Err(resp)) => return resp,
            Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        };
        let prev_gen = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).gen;
        state.patch_cache.lock().await.update(&current, &next, &patch, prev_gen);
        let next_gen = {
            let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.set_db(next.clone());
            cache.gen
        };
        state.patch_cache.lock().await.adopt_gen(next_gen);
        let state_bg = state.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let etag = compute_db_etag(&state_bg, &next);
            *state_bg.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag);
            schedule_db_persist(state_bg, "asset-manifest");
        })
        .await;
        Json(enriched).into_response()
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

/// locateAssetManifestOwner: which collection entry holds this owner and
/// under which key its descriptor lives.
fn locate_asset_manifest_owner(db: &Value, kind: &str, owner_id: &str) -> Option<(String, usize, String, bool)> {
    let (collection, descriptor_key, nested) = match kind {
        "module" => ("modules", "assetManifest", false),
        "character" => ("characters", "additionalAssetManifest", false),
        "persona-module" => ("personas", "assetManifest", true),
        _ => return None,
    };
    let owners = db.get(collection)?.as_array()?;
    for (index, owner) in owners.iter().enumerate() {
        let existing = if nested {
            owner
                .get("embeddedModule")
                .and_then(|e| e.get(descriptor_key))
                .and_then(|d| d.get("ownerId"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        } else {
            owner.get(descriptor_key).and_then(|d| d.get("ownerId")).and_then(|v| v.as_str()).map(str::to_string)
        };
        let id = existing.unwrap_or_else(|| match kind {
            "module" => manifests::module_owner_id(owner, index),
            "character" => manifests::character_owner_id(owner, index),
            _ => manifests::persona_owner_id(owner, index),
        });
        if id == owner_id {
            return Some((collection.to_string(), index, descriptor_key.to_string(), nested));
        }
    }
    None
}

fn replace_cached_asset_manifest_descriptor(
    db: &Value,
    collection: &str,
    index: usize,
    descriptor_key: &str,
    nested: bool,
    descriptor: &Value,
) -> Option<Value> {
    let list = db.get(collection)?.as_array()?;
    let owner = list.get(index)?;
    let mut next_owner = owner.clone();
    if nested {
        let mut embedded = next_owner.get("embeddedModule").cloned().unwrap_or_else(|| json!({}));
        embedded.as_object_mut()?.insert(descriptor_key.to_string(), descriptor.clone());
        next_owner.as_object_mut()?.insert("embeddedModule".into(), embedded);
    } else {
        next_owner.as_object_mut()?.insert(descriptor_key.to_string(), descriptor.clone());
    }
    let mut next_list = list.clone();
    next_list[index] = next_owner;
    let mut next = db.clone();
    next.as_object_mut()?.insert(collection.to_string(), Value::Array(next_list));
    Some(next)
}

// ── Bulk assets ──────────────────────────────────────────────────────────────

async fn bulk_read_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let content = match read_body_limited(&headers, body, httpx::JSON_LIMIT).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    let Ok(parsed_keys) = serde_json::from_slice::<Value>(&content) else {
        return err_json(StatusCode::BAD_REQUEST, "Body must be a JSON array of keys");
    };
    let Some(keys_arr) = parsed_keys.as_array() else {
        return err_json(StatusCode::BAD_REQUEST, "Body must be a JSON array of keys");
    };
    if keys_arr.len() > BULK_READ_MAX_KEYS {
        return err_json(StatusCode::PAYLOAD_TOO_LARGE, &format!("Too many keys requested in bulk-read (max {BULK_READ_MAX_KEYS})"));
    }
    let keys: Vec<String> = keys_arr
        .iter()
        .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string))
        .collect();
    if keys.iter().any(|k| k.starts_with("inlay_info/")) {
        if let Some(resp) = inlay_path_change_gate(&state) {
            return resp;
        }
    }
    let accepts_binary = headers.get("accept").and_then(|v| v.to_str().ok()).unwrap_or("").contains("application/octet-stream");
    let state2 = state.clone();
    let work = tokio::task::spawn_blocking(move || -> Result<Response, Response> {
        let inlay_dir = state2.inlay_dir();
        let resolve = |key: &str| -> Option<Vec<u8>> {
            if is_internal_secret_kv_key(key) {
                return None;
            }
            let mut value = if key.starts_with("inlay_info/") {
                inlay::read_inlay_info_payload(&state2.db, &inlay_dir, key.strip_prefix("inlay_info/").unwrap())
            } else {
                None
            };
            if value.is_none() {
                value = state2.db.kv_get(key);
            }
            value
        };
        if accepts_binary {
            let mut total = 4usize;
            let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
            for key in &keys {
                let Some(value) = resolve(key) else { continue };
                total = total.saturating_add(4 + key.len() + 4 + value.len());
                if total > BULK_READ_MAX_BYTES {
                    return Err(err_json(StatusCode::PAYLOAD_TOO_LARGE, "Bulk-read response exceeds maximum allowed size"));
                }
                entries.push((key.as_bytes().to_vec(), value));
            }
            let mut out = Vec::with_capacity(total);
            out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
            for (key, value) in &entries {
                out.extend_from_slice(&(key.len() as u32).to_be_bytes());
                out.extend_from_slice(key);
                out.extend_from_slice(&(value.len() as u32).to_be_bytes());
                out.extend_from_slice(value);
            }
            let mut res = Response::new(Body::from(out));
            res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
            return Ok(res);
        }
        let mut results: Vec<Value> = Vec::new();
        let mut total = 2usize;
        for key in &keys {
            let Some(value) = resolve(key) else { continue };
            total = total.saturating_add(key.len() + (value.len() * 4 / 3) + 32);
            if total > BULK_READ_MAX_BYTES {
                return Err(err_json(StatusCode::PAYLOAD_TOO_LARGE, "Bulk-read response exceeds maximum allowed size"));
            }
            use base64::Engine;
            results.push(json!({ "key": key, "value": base64::engine::general_purpose::STANDARD.encode(&value) }));
        }
        Ok(Json(results).into_response())
    })
    .await;
    match work {
        Ok(Ok(res)) | Ok(Err(res)) => res,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn bulk_write_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let content = match read_body_limited(&headers, body, httpx::JSON_LIMIT).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    let Ok(parsed_entries) = serde_json::from_slice::<Value>(&content) else {
        return err_json(StatusCode::BAD_REQUEST, "Body must be a JSON array of {key, value}");
    };
    let Some(entries_arr) = parsed_entries.as_array() else {
        return err_json(StatusCode::BAD_REQUEST, "Body must be a JSON array of {key, value}");
    };
    use base64::Engine;
    let mut decoded_entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(entries_arr.len());
    for entry in entries_arr {
        let key = entry.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let Some(val_b64) = entry.get("value").and_then(|v| v.as_str()) else {
            return err_json(StatusCode::BAD_REQUEST, "Each bulk-write entry requires string key and base64 value");
        };
        if key.is_empty() {
            return err_json(StatusCode::BAD_REQUEST, "Each bulk-write entry requires string key and base64 value");
        }
        if key == DB_BLOB_KEY
            || is_internal_secret_kv_key(key)
            || BULK_WRITE_RESERVED_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        {
            return err_json_with(StatusCode::BAD_REQUEST, &format!("Key cannot be written through bulk-write: {key}"), json!({}));
        }
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(val_b64) else {
            return err_json(StatusCode::BAD_REQUEST, &format!("Invalid base64 payload for key: {key}"));
        };
        decoded_entries.push((key.to_string(), bytes));
    }
    let _patch_guard = state.patch_lock.lock().await;
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let count = decoded_entries.len();
    let state2 = state.clone();
    let written = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let now = now_ms() as i64;
        for chunk in decoded_entries.chunks(BULK_BATCH) {
            state2
                .db
                .with(|c| {
                    let tx = c.transaction()?;
                    {
                        let mut stmt = tx.prepare_cached(
                            "INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?1, ?2, ?3)",
                        )?;
                        for (k, bytes) in chunk {
                            stmt.execute(rusqlite::params![k, bytes, now])?;
                        }
                    }
                    tx.commit()?;
                    Ok(())
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .await;
    match written {
        Ok(Ok(())) => Json(json!({ "success": true, "count": count })).into_response(),
        Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &err),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

// ── Storage dashboard ────────────────────────────────────────────────────────

fn compute_asset_sweep(state: &AppState, include_assets: bool, asset_grace_ms: u64, include_remotes: bool) -> Value {
    let db_obj: Arc<Value>;
    let mut asset_victims: Vec<(String, u64)> = Vec::new();
    let mut uncleanable: HashSet<String> = HashSet::new();
    let mut assets: Vec<(String, u64)> = Vec::new();
    if include_assets {
        if let Err(fail) = flush_pending_db(state) {
            return json!({ "error": fail });
        }
        let Some(raw) = state.db.kv_get(DB_BLOB_KEY) else { return json!({ "error": "No database blob" }) };
        let Ok(decoded) = decode_risu_save(&raw) else { return json!({ "error": "Database decode failed" }) };
        db_obj = Arc::new(decoded);
        let mut names: Vec<String> = build_uncleanable_set(&db_obj, true);
        if let Err(err) = add_live_manifest_refs(&mut names, &state.manifests, &db_obj) {
            return json!({ "error": format!("Manifest reference scan failed — refusing to purge: {err}") });
        }
        if let Err(err) = add_archived_character_refs(&mut names, &state.db, &db_obj) {
            return json!({ "error": format!("Deactivated-character reference scan failed — refusing to purge: {err}") });
        }
        for bn in &names {
            uncleanable.insert(bn.clone());
        }
        if uncleanable.is_empty() {
            assets = state.db.kv_list_with_sizes("assets/").unwrap_or_default();
            if !assets.is_empty() {
                return json!({ "error": "Reference scan produced no references — refusing to purge" });
            }
        }
        for bn in collect_plugin_storage_asset_refs(&state.db) {
            uncleanable.insert(bn);
        }
        assets = state.db.kv_list_with_sizes("assets/").unwrap_or_default();
        let now = now_ms();
        asset_victims = assets
            .iter().filter(|&(key, _)| {
                let bn = stats_basename(&json!(key)).unwrap_or_default();
                if uncleanable.contains(&bn) {
                    return false;
                }
                if asset_grace_ms > 0 {
                    let updated = state.db.kv_get_updated_at(key).unwrap_or(0) as u64;
                    if now.saturating_sub(updated) <= asset_grace_ms {
                        return false;
                    }
                }
                true
            }).cloned()
            .collect();
    } else {
        if let Err(fail) = load_db_cache_if_missing(state) {
            return json!({ "error": fail });
        }
        let Some(cached) = db_cache_cached(state) else {
            return json!({ "error": "No database blob" });
        };
        db_obj = cached;
    }
    let mut remote_victims: Vec<(String, u64)> = Vec::new();
    let mut meta_creates: Vec<String> = Vec::new();
    let mut remotes_scanned = 0usize;
    if include_remotes {
        let mut character_ids: HashSet<String> = db_obj
            .get("characters")
            .and_then(|c| c.as_array())
            .map(|chars| chars.iter().filter_map(|c| c.get("chaId").and_then(|v| v.as_str()).map(str::to_string)).collect())
            .unwrap_or_default();
        for stub in archived_stubs_of(&db_obj) {
            character_ids.insert(stub.cha_id);
        }
        let remote_rows = state.db.kv_list_with_sizes("remotes/").unwrap_or_default();
        let remote_non_meta_keys: HashSet<&str> = remote_rows
            .iter()
            .filter(|(k, _)| !k.ends_with(".meta"))
            .map(|(k, _)| k.as_str())
            .collect();
        let now = now_ms();
        for (key, size) in &remote_rows {
            if key.ends_with(".meta") {
                continue;
            }
            remotes_scanned += 1;
            let base = key.strip_prefix("remotes/").unwrap_or(key);
            let Some(cha_id) = base.strip_suffix(".local.bin") else {
                continue;
            };
            if character_ids.contains(cha_id) {
                continue;
            }
            let meta_key = format!("{key}.meta");
            let Some(meta_size) = state.db.kv_size(&meta_key) else {
                meta_creates.push(meta_key);
                continue;
            };
            let newest_use = state.db.kv_get_updated_at(key).map(|v| v as u64).unwrap_or(0).max(
                state
                    .db
                    .kv_get(&meta_key)
                    .and_then(|m| serde_json::from_slice::<Value>(&m).ok())
                    .and_then(|m| m.get("lastUsed").and_then(|v| v.as_f64()).map(|v| v as u64))
                    .unwrap_or(0),
            );
            if now.saturating_sub(newest_use) > AUTO_SWEEP_GRACE_MS {
                remote_victims.push((key.clone(), *size));
                remote_victims.push((meta_key, meta_size));
            }
        }
        for (key, size) in &remote_rows {
            let Some(remote_key) = key.strip_suffix(".meta") else {
                continue;
            };
            if !remote_non_meta_keys.contains(remote_key) {
                remote_victims.push((key.clone(), *size));
            }
        }
    }
    let victims: Vec<(String, u64)> = asset_victims.iter().chain(remote_victims.iter()).cloned().collect();
    let now = now_ms();
    for meta_key in &meta_creates {
        let _ = state.db.kv_set(meta_key, format!("{{\"lastUsed\":{now}}}").as_bytes());
    }
    for (key, _) in &victims {
        let _ = state.db.kv_del(key);
    }
    let deleted = victims.len();
    let bytes: u64 = victims.iter().map(|(_, size)| *size).fold(0u64, u64::saturating_add);
    if deleted > 0 {
        let _ = state.db.checkpoint_wal();
    }
    json!({
        "ok": true,
        "deleted": asset_victims.len(),
        "assetsDeleted": asset_victims.len(),
        "remotesDeleted": remote_victims.len(),
        "bytes": bytes,
        "scanned": assets.len() + remotes_scanned,
    })
}

async fn db_stats_route(State(state): State<Arc<AppState>>, remote: httpx::MaybeConnectInfo, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if auth::rate_limit(&state, "db-stats", remote.0, 60, 60_000).is_some() {
        return err_json(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
    }
    let bdir0 = backups_dir(&state).await;
    let state2 = state.clone();
    let payload = tokio::task::spawn_blocking(move || {
        let state = &state2;
        let (page_size, page_count, freelist, auto_vacuum, journal_mode, chunk_stat, kv_rows, kv_total_bytes) = {
            let conn = state.db.conn();
            let pragma = |name: &str| -> i64 {
                conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0)).unwrap_or(0)
            };
            let page_size = pragma("page_size");
            let page_count = pragma("page_count");
            let freelist = pragma("freelist_count");
            let auto_vacuum = pragma("auto_vacuum");
            let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap_or_default();
            let chunk_stat: (i64, i64) = conn
                .query_row("SELECT COUNT(*), COALESCE(SUM(LENGTH(data)),0) FROM chunks", [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap_or((0, 0));
            let kv_rows = conn.query_row("SELECT COUNT(*) FROM kv", [], |r| r.get(0)).unwrap_or(0);
            let kv_total_bytes: i64 = conn.query_row("SELECT COALESCE(SUM(LENGTH(value)),0) FROM kv", [], |r| r.get(0)).unwrap_or(0);
            (page_size, page_count, freelist, auto_vacuum, journal_mode, chunk_stat, kv_rows, kv_total_bytes)
        };
        let orphan_chunk_bytes = state.db.reclaimable_chunk_bytes().unwrap_or(0) as i64;
        let live_chunked = state.db.is_db_blob_chunked().unwrap_or(false);
        let db_blob_size = state.db.kv_size(DB_BLOB_KEY).unwrap_or(0);
        let mut prefixes = serde_json::Map::new();
        prefixes.insert(DB_BLOB_KEY.into(), json!({ "totalSize": db_blob_size, "count": if db_blob_size > 0 { 1 } else { 0 } }));
        let backup_keys = state.db.kv_list(DB_BACKUP_PREFIX).unwrap_or_default();
        let plugin_sizes = PluginStorage::all_snapshot_sizes(&state.db);
        let mut backup_total = 0i64;
        let mut backup_oldest: Option<i64> = None;
        let mut backup_newest: Option<i64> = None;
        for key in &backup_keys {
            let logical = if is_snapshot_key(key) {
                plugin_sizes.get(&snapshot_plugin_id(key)).map(|s| s.1).unwrap_or(0) as i64
            } else { 0 };
            let size = state.db.kv_size(key).unwrap_or(0) as i64 + logical;
            backup_total += size;
            if let Some(ts) = key
                .strip_prefix(DB_BACKUP_PREFIX)
                .and_then(|s| s.strip_suffix(".bin"))
                .and_then(|s| s.parse::<i64>().ok())
                .and_then(|s| s.checked_mul(100))
            {
                backup_oldest = Some(backup_oldest.map(|o| o.min(ts)).unwrap_or(ts));
                backup_newest = Some(backup_newest.map(|n| n.max(ts)).unwrap_or(ts));
            }
        }
        prefixes.insert(DB_BACKUP_PREFIX.into(), json!({ "totalSize": backup_total, "count": backup_keys.len() }));
        let mut assets_items: Vec<(String, u64)> = Vec::new();
        let mut assets_bytes = 0u64;
        let mut inlay_meta_bytes = 0u64;
        let mut archive_bytes = 0u64;
        for prefix in ["assets/", "remotes/", "inlay/", "inlay_thumb/", "inlay_meta/", "inlay_info/", "coldstorage/", "archive/", "archive-meta/"] {
            let items = state.db.kv_list_with_sizes(prefix).unwrap_or_default();
            let total: u64 = items.iter().map(|(_, size)| *size).fold(0u64, u64::saturating_add);
            if prefix == "assets/" {
                assets_bytes = total;
                assets_items = items.clone();
            } else if prefix == "inlay_meta/" {
                inlay_meta_bytes = total;
            } else if prefix == "archive/" {
                archive_bytes = total;
            }
            prefixes.insert(prefix.into(), json!({ "totalSize": total, "count": items.len() }));
        }
        let dir = &state.save_dir;
        let files = json!({
            "db": stat_size(&dir.join("risuai.db")),
            "wal": stat_size(&dir.join("risuai.db-wal")),
            "shm": stat_size(&dir.join("risuai.db-shm")),
        });
        let (free, total) = disk_free_stat(dir);
        let disk = json!({ "free": free, "total": total });
        let bdir = bdir0;
        let (bfree, btotal) = disk_free_stat(&bdir);
        let same_as_save_dir = path_guard::same_filesystem(dir, &bdir);
        let backup_disk = json!({ "free": bfree, "total": btotal, "path": bdir.to_string_lossy(), "sameAsSaveDir": same_as_save_dir });
        let idir = state.inlay_dir();
        let (ifree, itotal) = disk_free_stat(&idir);
        let inlay_same_as_save_dir = path_guard::same_filesystem(dir, &idir);
        let inlay_disk = json!({ "free": ifree, "total": itotal, "path": idir.to_string_lossy(), "sameAsSaveDir": inlay_same_as_save_dir });
        let mut file_backups = json!({ "count": 0, "totalSize": 0, "oldest": null, "newest": null });
        if let Ok(entries) = std::fs::read_dir(&bdir) {
            let mut count = 0;
            let mut size = 0i64;
            let mut oldest: Option<f64> = None;
            let mut newest: Option<f64> = None;
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_backup_filename(&name) { continue; }
                let Ok(Some((_canon_path, st))) = path_guard::resolve_existing_regular_file_in_dir(&bdir, &name) else {
                    continue;
                };
                count += 1;
                size += st.len() as i64;
                let ts = st.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as f64);
                if let Some(ts) = ts {
                    oldest = Some(oldest.map(|o| o.min(ts)).unwrap_or(ts));
                    newest = Some(newest.map(|n| n.max(ts)).unwrap_or(ts));
                }
            }
            file_backups = json!({ "count": count, "totalSize": size, "oldest": oldest, "newest": newest });
        }
        // Quick estimates from live in-memory cache only — never cold-decode database.bin for /api/db/stats.
        let stripped = db_cache_cached(state);
        let mut trashed = json!({ "count": 0, "available": false });
        let mut orphan = json!({ "count": 0, "totalSize": 0, "available": false });
        let mut archive_orphan = json!({ "count": 0, "totalSize": 0, "available": false });
        if let Some(view) = &stripped {
            if view.get("characters").and_then(|c| c.as_array()).is_some() {
                let rows = list_orphan_archive_rows(&state.db, view);
                archive_orphan = json!({ "count": rows.0.len(), "totalSize": rows.2, "available": true });
                let mut trash_count = 0;
                for c in view.get("characters").and_then(|c| c.as_array()).unwrap() {
                    if c.get("trashTime").and_then(|v| v.as_i64()).unwrap_or(0) != 0 { trash_count += 1; }
                }
                for stub in archived_stubs_of(view) {
                    if stub.trashed_at.is_some() { trash_count += 1; }
                }
                trashed = json!({ "count": trash_count, "available": true });
                // node wraps the whole scan in try/catch: a failing reference scan
                // reports `available: false` rather than calling everything orphan.
                let scanned = (|| -> Result<Value, String> {
                    let mut names: Vec<String> = build_uncleanable_set(view, true);
                    add_live_manifest_refs(&mut names, &state.manifests, view)?;
                    add_archived_character_refs(&mut names, &state.db, view)?;
                    for bn in collect_plugin_storage_asset_refs(&state.db) { names.push(bn); }
                    let set: HashSet<String> = names.into_iter().collect();
                    let mut count = 0;
                    let mut size = 0u64;
                    for (key, item) in &assets_items {
                        let bn = stats_basename(&json!(key)).unwrap_or_default();
                        if !set.contains(&bn) { count += 1; size = size.saturating_add(*item); }
                    }
                    Ok(json!({ "count": count, "totalSize": size, "available": true }))
                })();
                if let Ok(value) = scanned {
                    orphan = value;
                }
            }
        }
        let inlay_fs_bytes = sum_inlay_fs_bytes(state);
        let estimated_backup_size = estimate_server_backup_size_with(
            state,
            db_blob_size,
            assets_bytes,
            inlay_meta_bytes,
            archive_bytes,
            inlay_fs_bytes,
        );
        json!({
            "files": files,
            "disk": disk,
            "backupDisk": backup_disk,
            "inlayDisk": inlay_disk,
            "sqlite": {
                "pageSize": page_size,
                "pageCount": page_count,
                "freelistCount": freelist,
                "reclaimable": freelist * page_size,
                "journalMode": journal_mode,
                "autoVacuum": auto_vacuum,
            },
            "chunks": { "count": chunk_stat.0, "bytes": chunk_stat.1, "orphanBytes": orphan_chunk_bytes, "liveChunked": live_chunked },
            "prefixes": prefixes,
            "kvRows": kv_rows,
            "kvTotalBytes": kv_total_bytes,
            "estimatedBackupSize": estimated_backup_size,
            "inlayFsBytes": inlay_fs_bytes,
            "backups": {
                "kv": { "count": backup_keys.len(), "totalSize": backup_total, "oldest": backup_oldest, "newest": backup_newest },
                "file": file_backups,
            },
            "trashed": trashed,
            "orphan": orphan,
            "archiveOrphan": archive_orphan,
            "etag": state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        })
    })
    .await;
    match payload {
        Ok(value) => Json(value).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}


async fn db_stats_characters_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let state = &state2;
        ensure_chat_store(state);
        let db_obj: Arc<Value> = if let Some(cached) = db_cache_cached(state) {
            cached
        } else {
            let Some(raw) = state.db.kv_get(DB_BLOB_KEY) else {
                return Ok(json!({ "characters": [], "orphan": { "count": 0, "totalSize": 0 }, "chatBytesNote": "estimate" }));
            };
            let Ok(decoded) = decode_risu_save(&raw) else {
                return Err((StatusCode::INTERNAL_SERVER_ERROR, "Database decode failed".to_string()));
            };
            Arc::new(decoded)
        };
        let asset_rows = state.db.kv_list_with_sizes("assets/").unwrap_or_default();
        let mut asset_size: HashMap<String, u64> = HashMap::with_capacity(asset_rows.len());
        for (key, size) in &asset_rows {
            if let Some(bn) = stats_basename(&json!(key)) {
                asset_size.insert(bn, *size);
            }
        }
        let mut remote_size: HashMap<String, u64> = HashMap::new();
        for (key, size) in state.db.kv_list_with_sizes("remotes/").unwrap_or_default() {
            let bn = stats_basename(&json!(key)).unwrap_or_default();
            let bn = bn.strip_suffix(".meta").unwrap_or(&bn);
            let cha_id = bn.strip_suffix(".local.bin").unwrap_or(bn);
            if !cha_id.is_empty() {
                *remote_size.entry(cha_id.to_string()).or_insert(0) += size;
            }
        }
        let mut claimed: HashSet<String> = HashSet::new();
        let mut characters: Vec<Value> = Vec::new();
        let chars = db_obj.get("characters").and_then(|c| c.as_array());
        for cha in chars.into_iter().flatten() {
            let mut refs: Vec<String> = Vec::new();
            let mut collect = |v: Option<&Value>| { if let Some(v) = v { if let Some(bn) = stats_basename(v) { refs.push(bn); } } };
            collect(cha.get("image"));
            if let Some(list) = cha.get("emotionImages").and_then(|e| e.as_array()) {
                for em in list { collect(em.get(1)); }
            }
            if let Some(list) = cha.get("additionalAssets").and_then(|e| e.as_array()) {
                for em in list { collect(em.get(1)); }
            } else if let Some(mid) = cha.get("additionalAssetManifest").and_then(|d| d.get("id")).and_then(|v| v.as_str()) {
                if let Some(items) = state.manifests.load_items(mid) {
                    for em in items.as_array().into_iter().flatten() { collect(em.get(1)); }
                }
            }
            if let Some(files) = cha.get("vits").and_then(|v| v.get("files")).and_then(|f| f.as_object()) {
                for value in files.values() { collect(Some(value)); }
            }
            if let Some(list) = cha.get("ccAssets").and_then(|a| a.as_array()) {
                for a in list { collect(a.get("uri")); }
            }
            let mut img_bytes = 0u64;
            for bn in &refs {
                if claimed.contains(bn) { continue; }
                if let Some(sz) = asset_size.get(bn) {
                    img_bytes = img_bytes.saturating_add(*sz);
                    claimed.insert(bn.clone());
                }
            }
            let cha_id = cha.get("chaId").and_then(|v| v.as_str()).unwrap_or("");
            let remote_bytes = remote_size.get(cha_id).copied().unwrap_or(0);
            let mut chat_bytes = state.chat_store.chats_bytes_of(cha_id);
            if chat_bytes == 0 && !state.chat_store.is_initialized() {
                if let Some(list) = cha.get("chats").and_then(|c| c.as_array()) {
                    chat_bytes = list.iter().map(|c| json_byte_len_without_key(c, None)).fold(0u64, u64::saturating_add);
                }
            }
            let card_bytes = json_byte_len_without_key(cha, Some("chats"));
            let total_img = img_bytes.saturating_add(remote_bytes);
            let total_bytes = card_bytes.saturating_add(total_img).saturating_add(chat_bytes);
            characters.push(json!({
                "chaId": cha_id,
                "name": cha.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                "image": cha.get("image").and_then(|v| v.as_str()).unwrap_or(""),
                "trashed": cha.get("trashTime").and_then(|v| v.as_i64()).unwrap_or(0) != 0,
                "cardBytes": card_bytes,
                "imgBytes": total_img,
                "chatBytes": chat_bytes,
                "totalBytes": total_bytes,
            }));
        }
        for stub in archived_stubs_of(&db_obj) {
            let meta = read_archive_meta(&state.db, &stub.cha_id, stub.archived_at).ok().flatten();
            let refs: Vec<String> = match &meta {
                Some(meta) => meta.get("assetRefs").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_else(|| vec![stub.stub.get("image").and_then(|v| v.as_str()).unwrap_or("").to_string()]),
                None => vec![stub.stub.get("image").and_then(|v| v.as_str()).unwrap_or("").to_string()],
            };
            let mut img_bytes = remote_size.get(&stub.cha_id).copied().unwrap_or(0);
            for reference in &refs {
                let bn = stats_basename(&json!(reference)).unwrap_or_default();
                if bn.is_empty() || claimed.contains(&bn) { continue; }
                if let Some(sz) = asset_size.get(&bn) {
                    img_bytes = img_bytes.saturating_add(*sz);
                    claimed.insert(bn);
                }
            }
            let card_bytes = meta.as_ref().and_then(|m| m.get("cardBytes")).and_then(|v| v.as_u64()).unwrap_or(0);
            let chat_bytes = meta.as_ref().and_then(|m| m.get("chatBytes")).and_then(|v| v.as_u64()).unwrap_or(0);
            let archived_at = stub.archived_at;
            let payload = state.db.kv_size(&archive_key(&stub.cha_id, archived_at)).unwrap_or(0);
            characters.push(json!({
                "chaId": stub.cha_id,
                "name": stub.name,
                "image": stub.stub.get("image").and_then(|v| v.as_str()).unwrap_or(""),
                "trashed": stub.trashed_at.is_some(),
                "archived": true,
                "archiveMissing": meta.is_none() || payload == 0,
                "cardBytes": card_bytes,
                "imgBytes": img_bytes,
                "chatBytes": chat_bytes,
                "totalBytes": card_bytes.saturating_add(img_bytes).saturating_add(chat_bytes),
            }));
        }
        let mut orphan = json!({ "count": 0, "totalSize": 0, "available": false });
        {
            let mut names = build_uncleanable_set(&db_obj, true);
            let scanned = add_live_manifest_refs(&mut names, &state.manifests, &db_obj)
                .and_then(|()| add_archived_character_refs(&mut names, &state.db, &db_obj));
            if scanned.is_ok() {
                for bn in collect_plugin_storage_asset_refs(&state.db) { names.push(bn); }
                let set: HashSet<String> = names.into_iter().collect();
                let mut count = 0;
                let mut total = 0u64;
                for (key, size) in &asset_rows {
                    let bn = stats_basename(&json!(key)).unwrap_or_default();
                    if !set.contains(&bn) { count += 1; total = total.saturating_add(*size); }
                }
                orphan = json!({ "count": count, "totalSize": total, "available": true });
            }
        }
        characters.sort_by(|a, b| b.get("totalBytes").and_then(|v| v.as_u64()).unwrap_or(0).cmp(&a.get("totalBytes").and_then(|v| v.as_u64()).unwrap_or(0)).then_with(|| b.get("archived").is_some().cmp(&a.get("archived").is_some())));
        let etag = state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(json!({
            "characters": characters,
            "orphan": orphan,
            "chatBytesNote": "JSON.stringify estimate; on-disk msgpack ~0.6x",
            "etag": etag,
        }))
    })
    .await;
    match res {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err((status, msg))) => err_json(status, &msg),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn db_stats_modules_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let state = &state2;
        let db_obj: Arc<Value> = if let Some(cached) = db_cache_cached(state) {
            cached
        } else {
            let Some(raw) = state.db.kv_get(DB_BLOB_KEY) else {
                return json!({ "modules": [] });
            };
            let Ok(decoded) = decode_risu_save(&raw) else {
                return json!({ "modules": [] });
            };
            Arc::new(decoded)
        };
        let mut asset_size: HashMap<String, u64> = HashMap::new();
        for (key, size) in state.db.kv_list_with_sizes("assets/").unwrap_or_default() {
            if let Some(bn) = stats_basename(&json!(key)) {
                asset_size.insert(bn, size);
            }
        }
        let list = db_obj.get("modules").and_then(|m| m.as_array());
        let mut modules: Vec<Value> = Vec::new();
        for m in list.into_iter().flatten() {
            let id = m.get("id").or_else(|| m.get("namespace")).or_else(|| m.get("name")).and_then(|v| v.as_str()).unwrap_or("");
            let name = m.get("name").or_else(|| m.get("namespace")).and_then(|v| v.as_str()).unwrap_or("");
            let body_bytes = json_byte_len_without_key(m, Some("assets"));
            let mut seen = HashSet::new();
            let mut asset_bytes = 0u64;
            if let Some(assets) = m.get("assets").and_then(|a| a.as_array()) {
                for a in assets {
                    let Some(bn) = a.get(1).and_then(|v| v.as_str()).and_then(|v| stats_basename(&json!(v))) else { continue };
                    if seen.insert(bn.clone()) {
                        if let Some(size) = asset_size.get(&bn) {
                            asset_bytes = asset_bytes.saturating_add(*size);
                        }
                    }
                }
            } else if let Some(mid) = m.get("assetManifest").and_then(|d| d.get("id")).and_then(|v| v.as_str()) {
                if let Some(items) = state.manifests.load_items(mid) {
                    for a in items.as_array().into_iter().flatten() {
                        let Some(bn) = a.get(1).and_then(|v| v.as_str()).and_then(|v| stats_basename(&json!(v))) else { continue };
                        if seen.insert(bn.clone()) {
                            if let Some(size) = asset_size.get(&bn) {
                                asset_bytes = asset_bytes.saturating_add(*size);
                            }
                        }
                    }
                }
            }
            let total_bytes = body_bytes.saturating_add(asset_bytes);
            modules.push(json!({ "id": id, "name": name, "bodyBytes": body_bytes, "assetBytes": asset_bytes, "totalBytes": total_bytes }));
        }
        modules.sort_by(|a, b| b["totalBytes"].as_u64().unwrap_or(0).cmp(&a["totalBytes"].as_u64().unwrap_or(0)));
        json!({ "modules": modules, "etag": state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone() })
    })
    .await;
    match res {
        Ok(val) => Json(val).into_response(),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

const CHUNK_GC_BATCH_SIZE: usize = 128;

/// Issue #139: reclaim orphan chunks (and stale manifests) without VACUUM.
/// Each batch is a short transaction under a fresh patch_lock so ordinary saves
/// can interleave between batches.
async fn db_chunks_gc_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    if let Err(fail) = auth::check_active_session(&state, &headers, opts) {
        return auth_resp(fail);
    }
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let started = std::time::Instant::now();

    // Persist any debounced writes once before sweeping.
    let flush_state = state.clone();
    match tokio::task::spawn_blocking(move || -> Result<(), Response> {
        let _patch_guard = flush_state.patch_lock.blocking_lock();
        if let Some(resp) = import_gate(&flush_state) {
            return Err(resp);
        }
        flush_pending_db_unlocked(&flush_state).map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))
    }).await {
        Ok(Ok(())) => {}
        Ok(Err(resp)) => return resp,
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }

    let mut manifests_deleted = 0usize;
    loop {
        let batch_state = state.clone();
        let batch = tokio::task::spawn_blocking(move || -> Result<usize, Response> {
            let _patch_guard = batch_state.patch_lock.blocking_lock();
            if let Some(resp) = import_gate(&batch_state) {
                return Err(resp);
            }
            batch_state.db.delete_stale_chunk_manifests_batch(CHUNK_GC_BATCH_SIZE)
                .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
        }).await;
        let n = match batch {
            Ok(Ok(n)) => n,
            Ok(Err(resp)) => return resp,
            Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        };
        manifests_deleted += n;
        if n < CHUNK_GC_BATCH_SIZE {
            break;
        }
        tokio::task::yield_now().await;
    }

    let mut cursor = String::new();
    let mut chunks_reclaimed = 0usize;
    let mut bytes_reclaimed = 0u64;
    loop {
        let batch_state = state.clone();
        let batch_cursor = cursor.clone();
        let batch = tokio::task::spawn_blocking(move || -> Result<(String, usize, u64, bool), Response> {
            let _patch_guard = batch_state.patch_lock.blocking_lock();
            if let Some(resp) = import_gate(&batch_state) {
                return Err(resp);
            }
            batch_state.db.delete_orphan_chunks_batch(&batch_cursor, CHUNK_GC_BATCH_SIZE)
                .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
        }).await;
        let (next_cursor, deleted, bytes, has_more) = match batch {
            Ok(Ok(out)) => out,
            Ok(Err(resp)) => return resp,
            Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        };
        cursor = next_cursor;
        chunks_reclaimed += deleted;
        bytes_reclaimed += bytes;
        if !has_more {
            break;
        }
        tokio::task::yield_now().await;
    }

    let remaining_state = state.clone();
    let remaining_bytes = tokio::task::spawn_blocking(move || remaining_state.db.reclaimable_chunk_bytes().unwrap_or(0))
        .await
        .unwrap_or(0);
    let elapsed_ms = started.elapsed().as_millis() as u64;
    Json(json!({
        "ok": true,
        "chunksReclaimed": chunks_reclaimed,
        "bytesReclaimed": bytes_reclaimed,
        "manifestsDeleted": manifests_deleted,
        "elapsedMs": elapsed_ms,
        "remainingBytes": remaining_bytes,
    })).into_response()
}

async fn db_optimize_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = _session_guard;
        let _patch_guard = state2.patch_lock.blocking_lock();
        if let Some(resp) = import_gate(&state2) {
            return resp;
        }
        let state = &state2;
        let pre = stat_size(&state.save_dir.join("risuai.db"));
        let (free, _) = disk_free_stat(&state.save_dir);
        if pre > 0 && free.unwrap_or(i64::MAX) < (pre as f64 * 2.2) as i64 {
            return err_json_with(StatusCode::BAD_REQUEST, "Insufficient disk space for VACUUM", json!({ "required": (pre as f64 * 2.2) as i64, "free": free }));
        }
        if let Err(fail) = flush_pending_db_unlocked(state) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
        }
        let chunks_reclaimed = state.db.gc_chunks().unwrap_or(0);
        let _ = state.db.checkpoint_wal();
        let _ = state.db.with(|c| c.execute("PRAGMA temp_store = FILE", []));
        let result = state.db.with(|c| c.execute("VACUUM", []));
        let _ = state.db.with(|c| c.execute("PRAGMA temp_store = MEMORY", []));
        let _ = state.db.checkpoint_wal();
        let post = stat_size(&state.save_dir.join("risuai.db"));
        Json(json!({ "ok": result.is_ok(), "preDbSize": pre, "postDbSize": post, "reclaimed": (pre - post).max(0), "chunksReclaimed": chunks_reclaimed })).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn db_wal_checkpoint_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = _session_guard;
        let _patch_guard = state2.patch_lock.blocking_lock();
        if let Some(resp) = import_gate(&state2) {
            return resp;
        }
        let state = &state2;
        let wal = state.save_dir.join("risuai.db-wal");
        let pre = stat_size(&wal);
        if let Err(fail) = flush_pending_db_unlocked(state) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
        }
        let _ = state.db.checkpoint_wal();
        let post = stat_size(&wal);
        Json(json!({ "ok": true, "preWalSize": pre, "postWalSize": post, "reclaimed": (pre - post).max(0) })).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn db_snapshots_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let plugin_sizes = PluginStorage::all_snapshot_sizes(&state2.db);
        let mut out: Vec<Value> = state2
            .db
            .kv_list(DB_BACKUP_PREFIX)
            .unwrap_or_default()
            .iter()
            .filter(|key| is_snapshot_key(key))
            .map(|key| {
                let ts = key
                    .strip_prefix(DB_BACKUP_PREFIX)
                    .and_then(|s| s.strip_suffix(".bin"))
                    .and_then(|s| s.parse::<i64>().ok())
                    .and_then(|s| s.checked_mul(100));
                let size = state2.db.kv_size(key).unwrap_or(0) as i64
                    + plugin_sizes.get(&snapshot_plugin_id(key)).map(|s| s.1).unwrap_or(0) as i64;
                json!({ "key": key, "size": size, "timestamp": ts })
            })
            .collect();
        out.sort_by(|a, b| (b["timestamp"].as_i64().unwrap_or(0)).cmp(&a["timestamp"].as_i64().unwrap_or(0)));
        out
    })
    .await
    {
        Ok(out) => Json(json!({ "snapshots": out })).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn db_snapshot_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let key = httpx::query_param_of(&query, "key").unwrap_or_default();
    if !is_snapshot_key(&key) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid snapshot key");
    }
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        match tokio::task::spawn_blocking(move || state2.db.delete_snapshot(&key)).await {
            Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
            Ok(Err(err)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Snapshot delete failed: {err}")),
            Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

fn snapshot_limits(state: &AppState) -> (i64, i64) {
    let parse = |key: &str, default: i64| -> i64 {
        state.db.kv_get(key).and_then(|v| String::from_utf8(v).ok()).and_then(|s| s.trim().parse().ok()).unwrap_or(default)
    };
    (parse(SNAPSHOT_LIMIT_COUNT_KEY, SNAPSHOT_LIMIT_DEFAULT_COUNT), parse(SNAPSHOT_LIMIT_BYTES_KEY, SNAPSHOT_LIMIT_DEFAULT_BYTES))
}

async fn db_snapshot_limits_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let (max_count, max_bytes) = snapshot_limits(&state);
    let usage = snapshot_usage(&state);
    Json(json!({
        "maxCount": max_count,
        "maxBytes": max_bytes,
        "currentCount": usage.0,
        "currentBytes": usage.1,
        "logicalBytes": usage.2,
        "bounds": { "minCount": SNAPSHOT_LIMIT_MIN_COUNT, "maxCount": SNAPSHOT_LIMIT_MAX_COUNT, "minBytes": SNAPSHOT_LIMIT_MIN_BYTES, "maxBytes": SNAPSHOT_LIMIT_MAX_BYTES },
        "defaults": { "count": SNAPSHOT_LIMIT_DEFAULT_COUNT, "bytes": SNAPSHOT_LIMIT_DEFAULT_BYTES },
    }))
    .into_response()
}

async fn db_snapshot_limits_put_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let raw_count = body.get("maxCount").and_then(|v| v.as_f64()).unwrap_or(-1.0);
    let raw_bytes = body.get("maxBytes").and_then(|v| v.as_f64()).unwrap_or(-1.0);
    if raw_count < SNAPSHOT_LIMIT_MIN_COUNT as f64 || raw_count > SNAPSHOT_LIMIT_MAX_COUNT as f64 {
        return err_json(StatusCode::BAD_REQUEST, &format!("maxCount out of range ({SNAPSHOT_LIMIT_MIN_COUNT}-{SNAPSHOT_LIMIT_MAX_COUNT})"));
    }
    if raw_bytes < SNAPSHOT_LIMIT_MIN_BYTES as f64 || raw_bytes > SNAPSHOT_LIMIT_MAX_BYTES as f64 {
        return err_json(StatusCode::BAD_REQUEST, "maxBytes out of range");
    }
    let max_count = raw_count as i64;
    let max_bytes = raw_bytes as i64;
    let _ = state.db.kv_set(SNAPSHOT_LIMIT_COUNT_KEY, max_count.to_string().as_bytes());
    let _ = state.db.kv_set(SNAPSHOT_LIMIT_BYTES_KEY, max_bytes.to_string().as_bytes());
    let removed = state.db.trim_snapshots_to_limits().unwrap_or((0, 0)).1;
    let usage = snapshot_usage(&state);
    Json(json!({ "maxCount": max_count, "maxBytes": max_bytes, "currentCount": usage.0, "currentBytes": usage.1, "logicalBytes": usage.2, "removed": removed })).into_response()
}

async fn db_snapshot_restore_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    struct RestoreSnapshotGuard(Arc<crate::db::Db>);
    impl Drop for RestoreSnapshotGuard {
        fn drop(&mut self) {
            self.0.set_restoring_snapshot(None);
        }
    }

    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: true };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if !is_snapshot_key(&key) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid snapshot key");
    }
    let _patch_guard = state.patch_lock.lock().await;
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let state2 = state.clone();
    tokio::task::spawn_blocking(move || {
        let Some(blob) = state2.db.kv_get(&key) else {
            return err_json(StatusCode::NOT_FOUND, "Snapshot not found");
        };
        // The flush below can take a new snapshot and trim the oldest — which may be
        // this very snapshot. Protect it while the flush runs.
        let _restore_guard = RestoreSnapshotGuard(state2.db.clone());
        state2.db.set_restoring_snapshot(Some(key.clone()));
        let flushed = flush_pending_db_unlocked(&state2);
        drop(_restore_guard);
        if let Err(fail) = flushed {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
        }
        if state2.db.kv_size(&key).is_none() {
            return err_json(StatusCode::NOT_FOUND, "Snapshot not found");
        }
        if let Err(err) = state2.db.restore_snapshot(&key, &snapshot_plugin_id(&key)) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Snapshot restore failed: {err}"));
        }
        if let Err(err) = state2.db.trim_snapshots_to_limits() {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Snapshot trim failed: {err}"));
        }
        invalidate_db_cache(&state2);
        state2.session_lock.revoke_all();
        let _ = state2.db.kv_del(REMOTE_MIGRATION_MARKER_KEY);
        if let Ok((db_obj, _)) = decode_database_with_persistent_chat_ids(&state2, &blob) {
            let db_obj = backups::init_chat_store_from_disk(&state2, &db_obj);
            let view = normalize_json(&strip_for_client(&state2, &db_obj, true));
            let etag = compute_db_etag(&state2, &view);
            *state2.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag);
            state2.db_cache.lock().unwrap_or_else(|e| e.into_inner()).set_db(view);
        }
        Json(json!({ "ok": true })).into_response()
    })
    .await
    .unwrap_or_else(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

async fn db_assets_purge_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = _session_guard;
        let _patch_guard = state2.patch_lock.blocking_lock();
        if let Some(resp) = import_gate(&state2) {
            return resp;
        }
        let sweep = compute_asset_sweep(&state2, true, 0, false);
        if sweep.get("error").is_some() {
            return (StatusCode::BAD_REQUEST, Json(sweep)).into_response();
        }
        Json(json!({ "ok": true, "deleted": sweep["deleted"], "bytes": sweep["bytes"], "scanned": sweep["scanned"] })).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn db_assets_auto_sweep_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let include_assets = body.get("assets").and_then(|v| v.as_bool()) == Some(true);
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = _session_guard;
        let _patch_guard = state2.patch_lock.blocking_lock();
        if let Some(resp) = import_gate(&state2) {
            return resp;
        }
        let sweep = compute_asset_sweep(&state2, include_assets, AUTO_SWEEP_GRACE_MS, true);
        if sweep.get("error").is_some() {
            return (StatusCode::BAD_REQUEST, Json(sweep)).into_response();
        }
        Json(sweep).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn db_archive_purge_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = _session_guard;
        let _patch_guard = state2.patch_lock.blocking_lock();
        if let Some(resp) = import_gate(&state2) {
            return resp;
        }
        let state = &state2;
        let _ = flush_pending_db_unlocked(state);
        let Some(view) = db_cache_view(state) else {
            return err_json(StatusCode::BAD_REQUEST, "Database unavailable — refusing to purge");
        };
        if view.get("characters").and_then(|c| c.as_array()).is_none() {
            return err_json(StatusCode::BAD_REQUEST, "Database decode failed — refusing to purge");
        }
        let result = purge_orphan_archive_rows(&state.db, &view);
        Json(result).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

// ── Server-side backups ──────────────────────────────────────────────────────

async fn backup_server_path_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let dir = backups_dir(&state).await;
    let default_dir = default_backups_dir(&state);
    Json(json!({
        "path": dir.to_string_lossy(),
        "default": default_dir.to_string_lossy(),
        "isDefault": path_guard::paths_equal(&dir, &default_dir),
    }))
    .into_response()
}

async fn backup_server_path_put_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let Some(raw) = body.get("path").and_then(|v| v.as_str()).map(str::to_string) else {
        return err_json(StatusCode::BAD_REQUEST, "Path required");
    };
    let previous = backups_dir(&state).await;
    let state2 = state.clone();
    let work = tokio::task::spawn_blocking(move || -> Result<(PathBuf, String), Response> {
        let root = server_root_dir();
        let extra_roots = std::env::var("POCKETRISU_ALLOWED_BACKUP_ROOTS").ok();
        let (resolved, allowed_root) = match path_guard::validate_backup_dir_path(
            &raw,
            &root,
            extra_roots.as_deref(),
            Some(&state2.save_dir),
        ) {
            Ok(pair) => pair,
            Err(msg) => return Err(err_json(StatusCode::BAD_REQUEST, &msg)),
        };
        let allow_equal = !path_guard::same_real_path(&allowed_root, &root);
        if !path_guard::has_path_boundary(&allowed_root, &resolved, allow_equal) {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid backup path"));
        }
        if path_guard::paths_overlap(&resolved, &state2.inlay_dir()) {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "Backup path cannot overlap with the inlay asset storage directory.",
            ));
        }
        match std::fs::symlink_metadata(&resolved) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(err_json(StatusCode::BAD_REQUEST, "Path is not a directory"));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::create_dir_all(&resolved).is_err() {
                    return Err(err_json(StatusCode::BAD_REQUEST, "Path is not writable"));
                }
            }
            Err(_) => return Err(err_json(StatusCode::BAD_REQUEST, "Path is not writable")),
        }
        if !path_guard::is_path_inside_dir(&allowed_root, &resolved, allow_equal, true) {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid backup path"));
        }
        let probe_name = format!(".risu-write-probe-{}", now_ms());
        let Ok(probe) = path_guard::resolve_path_inside_dir(&resolved, &probe_name) else {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid backup path"));
        };
        if !path_guard::is_path_inside_dir(&allowed_root, &probe, false, true) {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid backup path"));
        }
        if std::fs::write(&probe, "").and_then(|_| std::fs::remove_file(&probe)).is_err() {
            return Err(err_json(StatusCode::BAD_REQUEST, "Path is not writable"));
        }
        let resolved_str = resolved.to_string_lossy().to_string();
        let _ = state2.db.kv_set(BACKUP_PATH_CONFIG_KEY, resolved_str.as_bytes());
        // server.cjs writeBackupPathMarker: plaintext marker the updater reads.
        let _ = std::fs::write(state2.save_dir.join("__backup_path"), &resolved_str);
        Ok((resolved, resolved_str))
    })
    .await;
    let (_resolved, resolved_str) = match work {
        Ok(Ok(pair)) => pair,
        Ok(Err(resp)) => return resp,
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    *state.backups_dir_config.lock().await = Some(resolved_str);
    let default_dir = default_backups_dir(&state);
    let dir = backups_dir(&state).await;
    Json(json!({
        "path": dir.to_string_lossy(),
        "previous": previous.to_string_lossy(),
        "default": default_dir.to_string_lossy(),
        "isDefault": path_guard::paths_equal(&dir, &default_dir),
    }))
    .into_response()
}

fn with_inlay_path_limit_header(mut res: Response) -> Response {
    res.headers_mut().insert("ratelimit-limit", HeaderValue::from_static("30"));
    res
}

async fn inlay_path_get_route(State(state): State<Arc<AppState>>, remote: httpx::MaybeConnectInfo, headers: HeaderMap) -> Response {
    if auth::rate_limit(&state, "inlay-path", remote.0, 30, 60_000).is_some() {
        return with_inlay_path_limit_header(err_json(StatusCode::TOO_MANY_REQUESTS, "Too many requests"));
    }
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return with_inlay_path_limit_header(auth_resp(fail));
    }
    let dir = state.inlay_dir();
    let is_default = path_guard::same_real_path(&dir, &state.default_inlay_dir);
    with_inlay_path_limit_header(
        Json(json!({
            "path": dir.to_string_lossy(),
            "default": state.default_inlay_dir.to_string_lossy(),
            "isDefault": is_default,
        }))
        .into_response(),
    )
}

async fn inlay_path_put_route(
    State(state): State<Arc<AppState>>,
    remote: httpx::MaybeConnectInfo,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if auth::rate_limit(&state, "inlay-path", remote.0, 30, 60_000).is_some() {
        return with_inlay_path_limit_header(err_json(StatusCode::TOO_MANY_REQUESTS, "Too many requests"));
    }
    with_inlay_path_limit_header(inlay_path_put_inner(state, headers, body).await)
}

async fn inlay_path_put_inner(
    state: Arc<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    let opts = CheckActiveSessionOpts {
        allow_expired: false,
        max_expired_age_ms: None,
        changes_data: true,
        allow_during_import: false,
        replaces_data: false,
    };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let content = match read_body_limited(&headers, body, 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };
    let Ok(parsed) = serde_json::from_slice::<Value>(&content) else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid JSON body");
    };
    let Some(obj) = parsed.as_object() else {
        return err_json(StatusCode::BAD_REQUEST, "Request body must be a JSON object");
    };
    let reset = match obj.get("reset") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return err_json(StatusCode::BAD_REQUEST, "reset must be a boolean"),
    };
    let raw_next: Option<String> = if reset {
        None
    } else {
        let Some(raw_path_str) = obj.get("path").and_then(|v| v.as_str()) else {
            return err_json(StatusCode::BAD_REQUEST, "Path must be a non-empty string");
        };
        if path_guard::has_unsafe_path_chars(raw_path_str) {
            return err_json(StatusCode::BAD_REQUEST, "Path contains invalid characters or traversal segments");
        }
        if raw_path_str.trim().is_empty() {
            return err_json(StatusCode::BAD_REQUEST, "Path required");
        }
        Some(raw_path_str.to_string())
    };
    let migrate = match obj.get("migrate") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return err_json(StatusCode::BAD_REQUEST, "migrate must be a boolean"),
    };
    let _path_guard = match try_acquire_inlay_path_change(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let active_backup_dir = backups_dir(&state).await;
    let previous = state.inlay_dir();
    let state2 = state.clone();
    let previous_bg = previous.clone();
    let work = tokio::task::spawn_blocking(move || -> Result<(PathBuf, bool, usize, usize), Response> {
        let root = server_root_dir();
        let inlay_roots_env = std::env::var("POCKETRISU_ALLOWED_INLAY_ROOTS").ok();
        let resolved = match raw_next {
            None => state2.default_inlay_dir.clone(),
            Some(raw_path_str) => {
                if path_guard::has_unsafe_path_chars(&raw_path_str) {
                    return Err(err_json(StatusCode::BAD_REQUEST, "Path contains invalid characters or traversal segments"));
                }
                match path_guard::validate_inlay_dir_path(
                    &raw_path_str,
                    &root,
                    &state2.default_inlay_dir,
                    inlay_roots_env.as_deref(),
                    &state2.save_dir,
                ) {
                    Ok((candidate, _allowed_root)) => candidate,
                    Err(msg) => return Err(err_json(StatusCode::BAD_REQUEST, &msg)),
                }
            }
        };
        if let Ok(meta) = std::fs::symlink_metadata(&resolved) {
            if meta.file_type().is_symlink() {
                return Err(err_json(StatusCode::BAD_REQUEST, "Inlay path cannot be a symbolic link"));
            }
            if !meta.is_dir() {
                return Err(err_json(StatusCode::BAD_REQUEST, "Path is not a directory"));
            }
        }
        let is_default = path_guard::same_real_path(&resolved, &state2.default_inlay_dir);
        if !is_default && path_guard::is_managed_inlay_path(&root, &resolved, &state2.default_inlay_dir, Some(&state2.save_dir)) {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "Inlay path cannot be inside PocketRisu app files or save/ (except the default save/inlays folder).",
            ));
        }
        if !is_default && path_guard::is_restricted_system_dir(&resolved) {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "Inlay path cannot be inside a restricted system directory.",
            ));
        }
        if path_guard::paths_overlap(&resolved, &active_backup_dir) {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "Inlay path cannot overlap with the server backup directory.",
            ));
        }
        let same_as_previous = path_guard::same_real_path(&resolved, &previous_bg);
        if !same_as_previous && path_guard::paths_overlap(&resolved, &previous_bg) {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "Inlay path cannot be inside or contain the current inlay storage directory.",
            ));
        }
        if std::fs::create_dir_all(&resolved).is_err() {
            return Err(err_json(StatusCode::BAD_REQUEST, "Path is not writable"));
        }
        let probe_name = format!(".risu-write-probe-{}-{:x}", now_ms(), rand::random::<u32>());
        let Ok(probe) = path_guard::resolve_path_inside_dir(&resolved, &probe_name) else {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid inlay path"));
        };
        if std::fs::write(&probe, "").and_then(|_| std::fs::remove_file(&probe)).is_err() {
            return Err(err_json(StatusCode::BAD_REQUEST, "Path is not writable"));
        }

        let mut migrated = 0usize;
        let mut skipped = 0usize;
        let mut sources_to_cleanup: Vec<PathBuf> = Vec::new();
        if !same_as_previous && migrate {
            let needed = inlay::directory_inlay_bytes(&previous_bg);
            if needed > 0 {
                let required = needed.saturating_add(needed / 20);
                let (free, _) = disk_free_stat(&resolved);
                if free.map(|f| f < 0 || (f as u64) < required).unwrap_or(false) {
                    return Err(err_json(
                        StatusCode::INSUFFICIENT_STORAGE,
                        "Insufficient disk space at the destination inlay directory",
                    ));
                }
            }
            match inlay::copy_inlay_directory(&previous_bg, &resolved) {
                Ok((m, s, srcs)) => {
                    migrated = m;
                    skipped = s;
                    sources_to_cleanup = srcs;
                }
                Err(err) => {
                    return Err(err_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &format!("Failed to migrate inlay files: {err}"),
                    ));
                }
            }
        }
        let Ok(marker_path) = path_guard::resolve_path_inside_dir(&resolved, inlay::INLAY_MIGRATION_MARKER) else {
            return Err(err_json(StatusCode::BAD_REQUEST, "Invalid inlay path"));
        };
        let _ = std::fs::write(marker_path, format!("{}", now_ms()).as_bytes());
        let resolved_str = resolved.to_string_lossy().to_string();
        if is_default {
            if let Err(err) = state2.db.kv_del(INLAY_PATH_CONFIG_KEY) {
                return Err(err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Failed to clear inlay path config: {err}"),
                ));
            }
            let _ = std::fs::remove_file(state2.save_dir.join(INLAY_PATH_MARKER_FILE));
        } else {
            if let Err(err) = state2.db.kv_set(INLAY_PATH_CONFIG_KEY, resolved_str.as_bytes()) {
                return Err(err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Failed to persist inlay path config: {err}"),
                ));
            }
            let _ = std::fs::write(state2.save_dir.join(INLAY_PATH_MARKER_FILE), resolved_str.as_bytes());
        }
        *state2.inlay_dir_config.write().unwrap_or_else(|e| e.into_inner()) = resolved.clone();
        if !same_as_previous && migrate {
            inlay::cleanup_migrated_inlay_source(&previous_bg, &sources_to_cleanup);
        }
        Ok((resolved, is_default, migrated, skipped))
    })
    .await;

    let (resolved, is_default, migrated, skipped) = match work {
        Ok(Ok(res)) => res,
        Ok(Err(resp)) => return resp,
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    Json(json!({
        "path": resolved.to_string_lossy(),
        "previous": previous.to_string_lossy(),
        "default": state.default_inlay_dir.to_string_lossy(),
        "isDefault": is_default,
        "migrated": migrated,
        "skipped": skipped,
        "migratedCount": migrated,
        "skippedCount": skipped,
    }))
    .into_response()
}

async fn boot_reminder_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let enabled = state.db.kv_get(BOOT_REMINDER_KEY).and_then(|v| String::from_utf8(v).ok()).map(|s| s.trim() == "1").unwrap_or(false);
    Json(json!({ "enabled": enabled })).into_response()
}

async fn boot_reminder_put_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let enabled = body.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    let _ = state.db.kv_set(BOOT_REMINDER_KEY, if enabled { b"1" } else { b"0" });
    Json(json!({ "enabled": enabled })).into_response()
}

async fn backup_server_list_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let dir = backups_dir(&state).await;
    let backups = tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut backups: Vec<Value> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_backup_filename(&name) {
                continue;
            }
            let Ok(Some((canon_path, stat))) = path_guard::resolve_existing_regular_file_in_dir(&dir, &name) else {
                continue;
            };
            let created = name
                .strip_prefix("risu-backup-")
                .and_then(|s| s.strip_suffix(".bin"))
                .and_then(|s| s.parse::<i64>().ok())
                .map(|v| v as f64)
                .or_else(|| stat_mtime_ms(&canon_path));
            backups.push(json!({ "filename": name, "size": stat.len(), "createdAt": created }));
        }
        backups.sort_by(|a, b| (b["createdAt"].as_f64().unwrap_or(0.0)).total_cmp(&a["createdAt"].as_f64().unwrap_or(0.0)));
        backups
    })
    .await
    .unwrap_or_default();
    Json(json!({ "backups": backups })).into_response()
}

async fn backup_server_download_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(filename): Path<String>) -> Response {
    // checkBackupDownloadAuth: header auth first, else session cookie + same-host check.
    let header_ok = auth::check_auth(&state, &headers, false).is_ok();
    if !header_ok {
        if !session_cookie_ok(&state, &headers) {
            return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
        }
        if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
            return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
        }
    }
    if !is_backup_filename(&filename) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename");
    }
    let dir = backups_dir(&state).await;
    let filename_check = filename.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        path_guard::resolve_existing_regular_file_in_dir(&dir, &filename_check)
    })
    .await;
    let (canon_path, stat) = match resolved {
        Ok(Ok(Some(found))) => found,
        Ok(Ok(None)) => return err_json(StatusCode::NOT_FOUND, "Backup file not found"),
        // Symlinked or escaping backup name: parity with Node — not found.
        Ok(Err(_)) => return err_json(StatusCode::NOT_FOUND, "Backup file not found"),
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    let Ok(file) = tokio::fs::File::open(&canon_path).await else {
        return err_json(StatusCode::NOT_FOUND, "Backup file not found");
    };
    let mut res = Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(file)));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("private, no-store"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        res.headers_mut().insert("content-disposition", v);
    }
    res.headers_mut().insert("content-length", HeaderValue::from(stat.len()));
    res
}

async fn backup_server_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(filename): Path<String>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if !is_backup_filename(&filename) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename");
    }
    let dir = backups_dir(&state).await;
    match tokio::task::spawn_blocking(move || {
        let _session_guard = _session_guard;
        match path_guard::resolve_existing_regular_file_in_dir(&dir, &filename) {
            Ok(Some((canon_path, _))) => match std::fs::remove_file(&canon_path) {
                Ok(()) => Ok(Json(json!({ "ok": true })).into_response()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(err_json(StatusCode::NOT_FOUND, "Backup file not found")),
                Err(_) => Err(err_json(StatusCode::INTERNAL_SERVER_ERROR, "Delete failed")),
            },
            Ok(None) => Err(err_json(StatusCode::NOT_FOUND, "Backup file not found")),
            // Symlinked or escaping backup name: parity with Node — not found.
            Err(_) => Err(err_json(StatusCode::NOT_FOUND, "Backup file not found")),
        }
    })
    .await
    {
        Ok(Ok(resp)) | Ok(Err(resp)) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Delete failed"),
    }
}

struct ServerBackupFlag(Arc<AppState>);
impl Drop for ServerBackupFlag {
    fn drop(&mut self) {
        self.0.server_backup_in_progress.store(false, Ordering::Release);
    }
}

async fn backup_server_save_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    let session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    // server.cjs: a server backup must not snapshot a library that an inlay
    // compression pass is rewriting.
    if state.inlay_compress.load(Ordering::Acquire) || state.inlay_path_change_in_progress.load(Ordering::Acquire) {
        return err_json(StatusCode::CONFLICT, "Another import or backup operation is already in progress");
    }
    if state
        .server_backup_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return err_json(StatusCode::CONFLICT, "Another server backup save is already in progress");
    }
    let server_backup_flag = ServerBackupFlag(state.clone());
    if state.import_in_progress.load(Ordering::Acquire)
        || state.inlay_compress.load(Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(Ordering::Acquire)
    {
        return err_json(StatusCode::CONFLICT, "Another import or backup operation is already in progress");
    }
    let dir = backups_dir(&state).await;
    let state_preflight = state.clone();
    let dir_preflight = dir.clone();
    let preflight = tokio::task::spawn_blocking(move || {
        let _patch_guard = state_preflight.patch_lock.blocking_lock();
        let _ = flush_pending_db_unlocked(&state_preflight);
        let estimate = estimate_server_backup_size(&state_preflight) as i64;
        let (free, _) = disk_free_stat(&dir_preflight);
        let required = (estimate as f64 * 1.05) as i64;
        (estimate, free, required)
    })
    .await;
    let (estimate, free, required) = match preflight {
        Ok(v) => v,
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    if estimate > 0 && free.unwrap_or(i64::MAX) < required {
        return err_json_with(StatusCode::BAD_REQUEST, &format!("Insufficient disk space (need ~{} MB, free {} MB)", required / 1024 / 1024, free.unwrap_or(0) / 1024 / 1024), json!({ "code": "insufficient_space", "required": required, "free": free }));
    }
    let stamp = now_ms();
    let filename = (0..1000)
        .map(|i| {
            if i == 0 {
                format!("risu-backup-{stamp}.bin")
            } else {
                format!("risu-backup-{}.bin", stamp.saturating_add(i))
            }
        })
        .find(|name| !dir.join(name).exists() && !dir.join(format!("{name}.tmp")).exists())
        .unwrap_or_else(|| format!("risu-backup-{}.bin", stamp));
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
    let state2 = state.clone();
    let dir2 = dir.clone();
    let filename2 = filename.clone();
    tokio::spawn(async move {
        let _backup_flag = server_backup_flag;
        let _ = tokio::task::spawn_blocking(move || {
            let _session_guard = session_guard;
            let _patch_guard = state2.patch_lock.blocking_lock();
            if state2.import_in_progress.load(Ordering::Relaxed)
                || state2.inlay_path_change_in_progress.load(Ordering::Relaxed)
            {
                let ndjson = |frame: Value| format!("{}\n", serde_json::to_string(&frame).unwrap());
                let _ = tx.blocking_send(ndjson(json!({ "type": "error", "message": "Another import is already in progress" })));
                return;
            }
            // Same reassembly as /api/backup/export (server.cjs:6430): the database
            // entry is a full-export reassembly (lazy chat bodies + plugin storage
            // ride inside database.risudat), and assets/coldstorage/inlay_meta/
            // inlay/inlay_sidecar ship as their own entries.
            let ndjson = |frame: Value| format!("{}\n", serde_json::to_string(&frame).unwrap());
            let Ok(tmp) = path_guard::resolve_path_inside_dir(&dir2, &format!("{filename2}.tmp")) else {
                let _ = tx.blocking_send(ndjson(json!({ "type": "error", "message": "Invalid backup path" })));
                return;
            };
            let Ok(final_path) = path_guard::resolve_path_inside_dir(&dir2, &filename2) else {
                let _ = tx.blocking_send(ndjson(json!({ "type": "error", "message": "Invalid backup path" })));
                return;
            };
            let result: Result<(), String> = (|| {
                let (entries, db_value) = backups::collect_export_entries(&state2, false, false, false)
                    .map_err(|err| format!("Backup collect failed: {err}"))?;
                let total_entries = entries.len() + usize::from(db_value.is_some());
                let total_bytes: u64 = entries.iter().map(|entry| entry.size).sum::<u64>()
                    + db_value.as_ref().map(|value| value.len() as u64).unwrap_or(0);
                let mut open_opts = std::fs::OpenOptions::new();
                open_opts.write(true).create_new(true);
                // server.cjs: backups carry the whole library (API keys included).
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    open_opts.mode(0o600);
                }
                let file = open_opts
                    .open(&tmp)
                    .map_err(|err| format!("Backup write failed: {err}"))?;
                let mut out = std::io::BufWriter::new(file);
                let mut written: usize = 0;
                let mut bytes_written: u64 = 0;
                for entry in &entries {
                    let data = match &entry.kind {
                        backups::EntryKind::Kv(key) => state2.db.kv_get(key),
                        backups::EntryKind::Buffer(buffer) => Some(buffer.clone()),
                        backups::EntryKind::File(path) => std::fs::read(path).ok(),
                    };
                    if let Some(data) = data {
                        let encoded = backups::try_encode_backup_entry(&entry.backup_name, &data)
                            .map_err(|err| format!("Backup write failed: {err}"))?;
                        out.write_all(&encoded)
                            .map_err(|err| format!("Backup write failed: {err}"))?;
                        bytes_written += data.len() as u64;
                    }
                    written += 1;
                    if (written.is_multiple_of(50) || written == entries.len())
                        && tx
                            .blocking_send(ndjson(json!({ "type": "progress", "current": written, "total": total_entries, "bytes": bytes_written, "totalBytes": total_bytes })))
                            .is_err()
                    {
                        return Err("Client disconnected during backup save".into());
                    }
                }
                if let Some(db_value) = &db_value {
                    let encoded = backups::try_encode_backup_entry("database.risudat", db_value)
                        .map_err(|err| format!("Backup write failed: {err}"))?;
                    out.write_all(&encoded)
                        .map_err(|err| format!("Backup write failed: {err}"))?;
                    bytes_written += db_value.len() as u64;
                }
                if tx
                    .blocking_send(ndjson(json!({ "type": "progress", "current": total_entries, "total": total_entries, "bytes": bytes_written, "totalBytes": total_bytes })))
                    .is_err()
                {
                    return Err("Client disconnected during backup save".into());
                }
                let file = out
                    .into_inner()
                    .map_err(|err| format!("Backup write failed: {}", err.error()))?;
                file.sync_all().map_err(|err| format!("Backup sync failed: {err}"))?;
                drop(file);
                // Atomic rename: only expose the file after a successful write + fsync.
                std::fs::rename(&tmp, &final_path).map_err(|err| format!("Backup rename failed: {err}"))?;
                let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
                let _ = tx.blocking_send(ndjson(json!({ "type": "done", "ok": true, "filename": filename2, "size": size, "dir": dir2.to_string_lossy() })));
                Ok(())
            })();
            if let Err(message) = result {
                let _ = std::fs::remove_file(&tmp);
                let _ = tx.blocking_send(ndjson(json!({ "type": "error", "message": message })));
            }
        })
        .await;
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(|line| Ok::<bytes::Bytes, std::io::Error>(line.into()));
    let body = Body::from_stream(stream);
    let mut res = Response::new(body);
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache, no-transform"));
    res
}

async fn backup_server_restore_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: true };
    let session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let Some(filename) = body.get("filename").and_then(|v| v.as_str()).map(str::to_string) else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename");
    };
    if !is_backup_filename(&filename) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename");
    }
    let dir = backups_dir(&state).await;
    let save_dir = state.save_dir.clone();
    let space = tokio::task::spawn_blocking(move || {
        let (canon_path, stat) = match path_guard::resolve_existing_regular_file_in_dir(&dir, &filename) {
            Ok(Some(found)) => found,
            Ok(None) => return Err(err_json(StatusCode::NOT_FOUND, "Backup file not found")),
            // Well-formed name that is a symlink (or escapes the backups dir
            // via realpath): parity with Node — "not found", not "invalid".
            Err(_) => return Err(err_json(StatusCode::NOT_FOUND, "Backup file not found")),
        };
        let total_bytes = stat.len();
        let required = total_bytes.saturating_mul(2);
        let (ok, free) = check_disk_space(&save_dir, required);
        if !ok {
            return Err(err_json_with(StatusCode::INSUFFICIENT_STORAGE, "Insufficient disk space", json!({ "available": free, "required": required })));
        }
        Ok((canon_path, total_bytes))
    })
    .await;
    let (path, total_bytes) = match space {
        Ok(Ok(pair)) => pair,
        Ok(Err(resp)) => return resp,
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    let import_flag = match try_acquire_import_flag(&state) {
        Ok(flag) => flag,
        Err(resp) => return resp,
    };
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let state2 = state.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
    tokio::spawn(async move {
        let _session_guard = session_guard;
        let _import_flag = import_flag;
        let tx_h = tx.clone();
        let ticker = AbortOnDrop(tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                if tx_h.send("{\"type\":\"heartbeat\"}\n".to_string()).await.is_err() {
                    break;
                }
            }
        }));
        let tx_p = tx.clone();
        let last_emit_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let last_emit_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let on_progress: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |bytes| {
            let now = now_ms();
            let prev_ms = last_emit_ms.load(Ordering::Relaxed);
            let prev_bytes = last_emit_bytes.load(Ordering::Relaxed);
            let done = total_bytes > 0 && bytes >= total_bytes;
            if !done && now.saturating_sub(prev_ms) < 100 && bytes.saturating_sub(prev_bytes) < 256 * 1024 {
                return;
            }
            last_emit_ms.store(now, Ordering::Relaxed);
            last_emit_bytes.store(bytes, Ordering::Relaxed);
            let _ = tx_p.try_send(format!("{{\"type\":\"progress\",\"bytes\":{bytes},\"totalBytes\":{total_bytes}}}\n"));
        });
        let outcome = if !is_regular_non_symlink(&path) {
            Err(backups::ImportError { status: StatusCode::NOT_FOUND, message: "Backup file not found".into(), code: "BACKUP_NOT_FOUND".into() })
        } else {
            match tokio::fs::File::open(&path).await {
                Ok(file) => {
                    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
                    backups::import_backup_from_source_with_options(
                        &state2,
                        body,
                        backups::backup_import_max_bytes(),
                        None,
                        Some(on_progress),
                    )
                    .await
                }
                Err(_) => Err(backups::ImportError { status: StatusCode::NOT_FOUND, message: "Backup file not found".into(), code: "BACKUP_NOT_FOUND".into() }),
            }
        };
        drop(ticker);
        match outcome {
            Ok(summary) => {
                let _ = tx
                    .send(format!(
                        "{}\n",
                        serde_json::to_string(&json!({ "type": "done", "ok": true, "assetsRestored": summary.assets_restored, "coldStorageFailed": summary.cold_storage_failed, "pluginStorageColdFailed": summary.plugin_storage_cold_failed })).unwrap()
                    ))
                    .await;
            }
            Err(err) => {
                let _ = tx
                    .send(format!("{}\n", serde_json::to_string(&json!({ "type": "error", "message": err.message })).unwrap()))
                    .await;
            }
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(|line| Ok::<bytes::Bytes, std::io::Error>(line.into()));
    let mut res = Response::new(Body::from_stream(stream));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache, no-transform"));
    res
}

// ── Chat content ─────────────────────────────────────────────────────────────

async fn chat_content_get_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((cha_id, chat_index)): Path<(String, String)>,
) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let expected_chat_id = headers.get("x-chat-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    let chat_index: usize = chat_index.parse().unwrap_or(usize::MAX);
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        ensure_chat_store(&state2);
        if let Some(expected) = &expected_chat_id {
            if let Some(char_chats) = state2.chat_store.chats_of(&cha_id) {
                if let Some(chat) = char_chats.get(expected).cloned() {
                    let mut chat = chat;
                    if !restore_cold_storage_chat(&state2.db, &mut chat) {
                        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Cold storage restore failed");
                    }
                    return send_chat_content(&headers, chat);
                }
            }
        }
        if let Err(fail) = flush_pending_db_pub(&state2) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
        }
        let Some(raw) = state2.db.kv_get(DB_BLOB_KEY) else {
            return err_json(StatusCode::NOT_FOUND, "Database not found");
        };
        let Ok(db_obj) = decode_risu_save(&raw) else {
            return err_json(StatusCode::NOT_FOUND, "Database not found");
        };
        let character = db_obj
            .get("characters")
            .and_then(|c| c.as_array())
            .and_then(|chars| chars.iter().find(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id.as_str())));
        let Some(chat) = character.and_then(|c| c.get("chats").and_then(|c| c.as_array())).and_then(|chats| chats.get(chat_index).cloned()) else {
            return err_json(StatusCode::NOT_FOUND, "Chat not found");
        };
        if let Some(expected) = &expected_chat_id {
            if chat.get("id").and_then(|v| v.as_str()) != Some(expected.as_str()) {
                return err_json(StatusCode::CONFLICT, "Chat ID mismatch — index may have shifted");
            }
        }
        let mut chat = chat;
        if !restore_cold_storage_chat(&state2.db, &mut chat) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Cold storage restore failed");
        }
        send_chat_content(&headers, chat)
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn chat_content_post_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((cha_id, chat_index)): Path<(String, String)>,
    body: Body,
) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let expected_chat_id = headers.get("x-chat-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    let is_gzip = headers.get("content-encoding").and_then(|v| v.to_str().ok()) == Some("gzip");
    let delta_base = read_chat_delta_base(&headers);
    // server.cjs: a delta header that is present but malformed must not fall
    // through to a full overwrite with only the delta tail.
    let delta_headers_present = headers.contains_key("x-chat-base-count") || headers.contains_key("x-chat-base-fp");
    if delta_headers_present && delta_base.is_none() {
        return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
    }
    let bytes = match read_body_limited(&headers, body, httpx::JSON_LIMIT).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let _ = chat_index;
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        match tokio::task::spawn_blocking(move || {
            // content-encoding: gzip — the client compresses big saves.
            let bytes = if is_gzip {
                const CHAT_MAX_GUNZIP_BYTES: usize = 256 * 1024 * 1024;
                let mut inflated = Vec::new();
                match flate2::read::MultiGzDecoder::new(bytes.as_slice())
                    .take((CHAT_MAX_GUNZIP_BYTES + 1) as u64)
                    .read_to_end(&mut inflated)
                {
                    Ok(_) if inflated.len() > CHAT_MAX_GUNZIP_BYTES => {
                        return err_json(StatusCode::PAYLOAD_TOO_LARGE, "Compressed chat payload exceeds maximum allowed size");
                    }
                    Ok(_) => inflated,
                    Err(_) => return err_json(StatusCode::BAD_REQUEST, "Invalid binary chat data"),
                }
            } else {
                bytes
            };
            let mut chat_data: Value = match decode_risu_save(&bytes) {
                Ok(v) => normalize_json(&v),
                Err(_) => match serde_json::from_slice(&bytes) {
                    Ok(v) => normalize_json(&v),
                    Err(_) => return err_json(StatusCode::BAD_REQUEST, "Invalid binary chat data"),
                },
            };
            let Some(expected) = expected_chat_id else {
                return err_json(StatusCode::BAD_REQUEST, "Chat data and x-chat-id required");
            };
            if !chat_data.is_object()
                || chat_data.get("message").and_then(|m| m.as_array()).is_none()
                || chat_data.get("_stub") == Some(&Value::Bool(true))
            {
                return err_json(StatusCode::BAD_REQUEST, "Chat data and x-chat-id required");
            }
            if delta_base.is_some() && chat_data.get("message").and_then(|m| m.as_array()).is_none() {
                return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
            }
            ensure_chat_store(&state2);
            if let Some((count, fp)) = delta_base {
                let stored = state2.chat_store.get_chat(&cha_id, &expected);
                let stored = match stored {
                    Some(mut s) => {
                        if restore_cold_storage_chat(&state2.db, &mut s) {
                            s
                        } else {
                            return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
                        }
                    }
                    None => {
                        return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
                    }
                };
                if !chat_prefix_matches(&stored, &(count, fp)) {
                    return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
                }
                let prefix: Vec<Value> = stored.get("message").and_then(|m| m.as_array()).unwrap().iter().take(count as usize).cloned().collect();
                let Some(incoming) = chat_data.get("message").and_then(|m| m.as_array()).cloned() else {
                    return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
                };
                if let Some(obj) = chat_data.as_object_mut() {
                    obj.insert("message".into(), Value::Array(prefix.into_iter().chain(incoming).collect()));
                }
            }
            state2.chat_store.set_chat(&cha_id, &expected, chat_data);
            // recordChatPost reads dbCache as it stands — a cold load here would
            // rebuild the store and drop the body just posted.
            let listed_in = db_cache_cached(&state2);
            state2.chat_store.record_chat_post(listed_in.as_deref(), &cha_id, &expected);
            schedule_db_persist(state2, "chat-content");
            Json(json!({ "success": true })).into_response()
        })
        .await
        {
            Ok(resp) => resp,
            Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

// ── Save-folder migration ────────────────────────────────────────────────────

const HEX_IMPORT_CLEAR_PREFIXES: &[&str] = &[
    "assets/",
    "inlay/",
    "inlay_thumb/",
    "inlay_meta/",
    "inlay_info/",
    "drafts/",
    "remotes/",
    "coldstorage/",
    crate::plugin_storage::PREFIX,
];

fn scan_hex_files_in_dir(dir: &std::path::Path) -> (usize, i64, bool) {
    let Ok(canon_dir) = std::fs::canonicalize(dir).map(path_guard::strip_windows_verbatim) else {
        return (0, 0, false);
    };
    let Ok(entries) = std::fs::read_dir(&canon_dir) else { return (0, 0, false) };
    let re = hex_re();
    let mut count = 0;
    let mut total = 0i64;
    let mut has_database = false;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !re.is_match(&name) {
            continue;
        }
        let Ok(Some((_, stat))) = path_guard::resolve_existing_regular_file_in_dir(&canon_dir, &name) else {
            continue;
        };
        count += 1;
        total += stat.len() as i64;
        if let Some(key) = httpx::hex_to_string(&name) {
            if key == DB_BLOB_KEY {
                has_database = true;
            }
        }
    }
    (count, total, has_database)
}

fn finalize_hex_import(state: &AppState, imported: usize) -> Value {
    state.session_lock.revoke_all();
    let idir = state.inlay_dir();
    inlay::clear_inlay_directory_contents(&idir);
    inlay::migrate_inlays_to_filesystem(&state.db, &idir);
    let marker = state.save_dir.join(".migrated_to_sqlite");
    let _ = std::fs::write(&marker, format!("{}", now_ms()));
    invalidate_db_cache(state);
    json!({ "ok": true, "imported": imported })
}

fn import_hex_entries(state: &AppState, entries: &[(String, Vec<u8>)]) -> Result<Value, String> {
    if entries.is_empty() {
        return Ok(json!({ "ok": true, "imported": 0 }));
    }
    if !entries.iter().any(|(k, _)| k == DB_BLOB_KEY) {
        return Err("Data does not contain database/database.bin".to_string());
    }
    // server.cjs: never wipe the live library for a database that cannot be read.
    if let Some((_, db_bytes)) = entries.iter().find(|(k, _)| k == DB_BLOB_KEY) {
        crate::backups::assert_backup_database_decodable(db_bytes).map_err(|err| err.message)?;
    }
    let entries: Vec<(String, Vec<u8>)> = entries
        .iter()
        .filter(|(k, _)| !MIGRATE_RESERVED_PREFIXES.iter().any(|prefix| k.starts_with(prefix)))
        .cloned()
        .collect();
    let _patch_guard = state.patch_lock.blocking_lock();
    let _ = flush_pending_db_unlocked(state);
    // server.cjs importHexEntries snapshots the PRE-import database first.
    let _ = state.db.create_backup_and_rotate(false);
    invalidate_db_cache(state);
    let imported = state
        .db
        .import_hex_entries_atomic(
            HEX_IMPORT_CLEAR_PREFIXES,
            &[REMOTE_MIGRATION_MARKER_KEY],
            entries.iter().map(|(k, v)| Ok((k.clone(), v.clone()))),
        )
        .map_err(|err| format!("Failed to import entries: {err}"))?;
    Ok(finalize_hex_import(state, imported))
}

fn import_hex_dir(state: &AppState, dir: &std::path::Path) -> Result<Value, String> {
    const SAVE_FOLDER_MAX_ENTRIES: usize = 100_000;
    let re = hex_re();
    let mut keys_and_paths: Vec<(String, PathBuf)> = Vec::new();
    let mut has_database = false;
    let canon_dir = std::fs::canonicalize(dir)
        .map(path_guard::strip_windows_verbatim)
        .map_err(|err| format!("Cannot access directory: {err}"))?;
    for entry in std::fs::read_dir(&canon_dir).map_err(|err| format!("Cannot access directory: {err}"))? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !re.is_match(&name) {
            continue;
        }
        let Ok(Some((canon_path, _))) = path_guard::resolve_existing_regular_file_in_dir(&canon_dir, &name) else {
            continue;
        };
        let Some(key) = httpx::hex_to_string(&name) else { continue };
        if is_internal_secret_kv_key(&key)
            || MIGRATE_RESERVED_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        {
            continue;
        }
        if key == DB_BLOB_KEY {
            has_database = true;
        }
        keys_and_paths.push((key, canon_path));
        if keys_and_paths.len() > SAVE_FOLDER_MAX_ENTRIES {
            return Err(format!("Save folder has too many entries (max {SAVE_FOLDER_MAX_ENTRIES})"));
        }
    }
    if keys_and_paths.is_empty() {
        return Ok(json!({ "ok": true, "imported": 0 }));
    }
    if !has_database {
        return Err("Data does not contain database/database.bin".to_string());
    }
    if let Some((_, db_path)) = keys_and_paths.iter().find(|(k, _)| k == DB_BLOB_KEY) {
        let raw = std::fs::read(db_path).map_err(|err| format!("Failed to read database: {err}"))?;
        crate::backups::assert_backup_database_decodable(&raw).map_err(|err| err.message)?;
    }
    let _patch_guard = state.patch_lock.blocking_lock();
    let _ = flush_pending_db_unlocked(state);
    let _ = state.db.create_backup_and_rotate(false);
    invalidate_db_cache(state);
    let imported = state
        .db
        .import_hex_entries_atomic(
            HEX_IMPORT_CLEAR_PREFIXES,
            &[REMOTE_MIGRATION_MARKER_KEY],
            keys_and_paths.into_iter().map(|(key, path)| {
                let value = std::fs::read(&path).map_err(|err| format!("Failed to read {}: {err}", path.display()))?;
                Ok((key, value))
            }),
        )
        .map_err(|err| format!("Failed to import entries: {err}"))?;
    Ok(finalize_hex_import(state, imported))
}

async fn migrate_scan_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let raw_path = body.get("path").cloned();
    let save_dir = state.save_dir.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = session_guard;
        let resolved = match path_guard::resolve_allowed_migration_dir(
            raw_path.as_ref(),
            &server_root_dir(),
            &save_dir,
        ) {
            Ok(p) => p,
            Err(msg) => return err_json(StatusCode::BAD_REQUEST, msg),
        };
        let Ok(stat) = std::fs::metadata(&resolved) else {
            return err_json(StatusCode::BAD_REQUEST, "Cannot access directory");
        };
        if !stat.is_dir() {
            return err_json(StatusCode::BAD_REQUEST, "Path is not a directory");
        }
        let (count, total_size, has_database) = scan_hex_files_in_dir(&resolved);
        Json(json!({ "count": count, "totalSize": total_size, "hasDatabase": has_database })).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn migrate_execute_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: true };
    let session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let import_flag = match try_acquire_import_flag(&state) {
        Ok(flag) => flag,
        Err(resp) => return resp,
    };
    let raw_path = body.get("path").cloned();
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = session_guard;
        let _flag = import_flag;
        let resolved = match path_guard::resolve_allowed_migration_dir(
            raw_path.as_ref(),
            &server_root_dir(),
            &state2.save_dir,
        ) {
            Ok(p) => p,
            Err(msg) => return err_json(StatusCode::BAD_REQUEST, msg),
        };
        let Ok(stat) = std::fs::metadata(&resolved) else {
            return err_json(StatusCode::BAD_REQUEST, "Cannot access directory");
        };
        if !stat.is_dir() {
            return err_json(StatusCode::BAD_REQUEST, "Path is not a directory");
        }
        match import_hex_dir(&state2, &resolved) {
            Ok(out) => Json(out).into_response(),
            Err(message) => err_json(StatusCode::BAD_REQUEST, &message),
        }
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

fn read_bounded_zip_entry(reader: impl std::io::Read, remaining: u64) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    reader.take(remaining.saturating_add(1)).read_to_end(&mut buffer)?;
    Ok(buffer)
}

fn extract_migrate_zip_entries(zip_bytes: &[u8], max_bytes: u64) -> Result<Vec<(String, Vec<u8>)>, String> {
    const SAVE_FOLDER_ZIP_MAX_ENTRIES: usize = 100_000;
    let re = hex_re();
    let mut reader = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|_| "Invalid or corrupted zip file".to_string())?;
    if reader.len() > SAVE_FOLDER_ZIP_MAX_ENTRIES {
        return Err("Zip archive exceeds maximum entry count".to_string());
    }
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total_uncompressed = 0u64;
    let cap = if max_bytes > 0 { max_bytes } else { 512 * 1024 * 1024 };
    let mut err_msg: Option<String> = None;
    for i in 0..reader.len() {
        let file = match reader.by_index(i) {
            Ok(f) => f,
            Err(_) => {
                err_msg = Some("Invalid or corrupted zip file".to_string());
                break;
            }
        };
        let basename = match file.name() {
            Ok(name) => name.rsplit('/').next().unwrap_or(name.as_ref()).to_string(),
            Err(_) => {
                err_msg = Some("Invalid or corrupted zip file".to_string());
                break;
            }
        };
        if !re.is_match(&basename) {
            continue;
        }
        let remaining = cap.saturating_sub(total_uncompressed);
        if file.size() > remaining {
            err_msg = Some("Decompressed zip exceeds max allowed size".to_string());
            break;
        }
        let Ok(buffer) = read_bounded_zip_entry(file, remaining) else {
            err_msg = Some("Invalid zip entry size".to_string());
            break;
        };
        let actual_len = buffer.len() as u64;
        if actual_len > remaining {
            err_msg = Some("Decompressed zip exceeds max allowed size".to_string());
            break;
        }
        match total_uncompressed.checked_add(actual_len) {
            Some(next) if next <= cap => total_uncompressed = next,
            _ => {
                err_msg = Some("Decompressed zip exceeds max allowed size".to_string());
                break;
            }
        }
        if buffer.is_empty() {
            continue;
        }
        let Some(key) = httpx::hex_to_string(&basename) else { continue };
        if is_internal_secret_kv_key(&key)
            || MIGRATE_RESERVED_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        {
            continue;
        }
        entries.push((key, buffer));
    }
    if let Some(msg) = err_msg {
        Err(msg)
    } else if entries.is_empty() {
        Err("No compatible hex files found in zip".to_string())
    } else {
        Ok(entries)
    }
}

async fn migrate_upload_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: true };
    let session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let import_flag = match try_acquire_import_flag(&state) {
        Ok(flag) => flag,
        Err(resp) => return resp,
    };
    let max_bytes = backups::backup_import_max_bytes();
    let drain_ceiling = max_bytes.saturating_mul(3).clamp(1024 * 1024, 3 * httpx::JSON_LIMIT as u64);
    let content_length: u64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    if max_bytes > 0 && content_length > max_bytes {
        drain_bounded(body, drain_ceiling).await;
        return with_connection_close(err_json(StatusCode::PAYLOAD_TOO_LARGE, "Zip file exceeds max allowed size"));
    }
    let zip_bytes = match backups::read_upload(body, max_bytes).await {
        Ok(bytes) => bytes,
        Err(err) if err.status == StatusCode::PAYLOAD_TOO_LARGE => {
            return with_connection_close(err_json(StatusCode::PAYLOAD_TOO_LARGE, "Zip file exceeds max allowed size"));
        }
        Err(err) => return with_connection_close(err_json_with(err.status, &err.message, json!({ "code": err.code }))),
    };
    let state2 = state.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = session_guard;
        let _flag = import_flag;
        let result = extract_migrate_zip_entries(&zip_bytes, max_bytes);
        let result = match result {
            Ok(entries) => import_hex_entries(&state2, &entries).map_err(|message| (StatusCode::BAD_REQUEST, message)),
            Err(message) => {
                let status = if message.contains("max allowed size") || message.contains("maximum entry count") {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                };
                Err((status, message))
            }
        };
        match result {
            Ok(out) => Json(out).into_response(),
            Err((status, message)) => err_json(status, &message),
        }
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn migrate_cleanup_scan_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    if let Err(fail) = auth::check_active_session(&state, &headers, opts) {
        return auth_resp(fail);
    }
    let save_dir = state.save_dir.clone();
    let res = tokio::task::spawn_blocking(move || {
        if !matches!(
            path_guard::resolve_existing_regular_file_in_dir(&save_dir, ".migrated_to_sqlite"),
            Ok(Some(_))
        ) {
            return err_json(StatusCode::BAD_REQUEST, "Migration has not been completed yet");
        }
        let (count, total_size, _) = scan_hex_files_in_dir(&save_dir);
        Json(json!({ "count": count, "totalSize": total_size })).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

async fn migrate_cleanup_execute_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let save_dir = state.save_dir.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _guard = _session_guard;
        if !matches!(
            path_guard::resolve_existing_regular_file_in_dir(&save_dir, ".migrated_to_sqlite"),
            Ok(Some(_))
        ) {
            return err_json(StatusCode::BAD_REQUEST, "Migration has not been completed yet");
        }
        let re = hex_re();
        let mut removed = 0;
        let mut freed = 0i64;
        for entry in std::fs::read_dir(&save_dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !re.is_match(&name) {
                continue;
            }
            let Ok(Some((canon_path, stat))) = path_guard::resolve_existing_regular_file_in_dir(&save_dir, &name) else {
                continue;
            };
            if std::fs::remove_file(&canon_path).is_ok() {
                removed += 1;
                freed += stat.len() as i64;
            }
        }
        Json(json!({ "ok": true, "removed": removed, "freedBytes": freed })).into_response()
    })
    .await;
    res.unwrap_or_else(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"))
}

// ── Inlay references / compress ──────────────────────────────────────────────

async fn inlay_references_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let _patch_guard = state.patch_lock.lock().await;
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        ensure_chat_store(&state2);
        let mut ref_counts: Map<String, Value> = Map::new();
        let mut total_messages = 0usize;
        let mut chats = 0usize;
        for (_, char_chats) in state2.chat_store.all_chats() {
            let list: Vec<Value> = char_chats.values().cloned().collect();
            chats += list.len();
            let counts = add_inlay_ref_counts(&list);
            total_messages += list.iter().filter_map(|c| c.get("message").and_then(|m| m.as_array())).map(|m| m.len()).sum::<usize>();
            if let Value::Object(map) = counts {
                for (id, value) in map {
                    let slot = ref_counts.entry(id).or_insert(json!(0));
                    *slot = json!(slot.as_i64().unwrap_or(0) + value.as_i64().unwrap_or(0));
                }
            }
        }
        let mut archived = 0usize;
        let metas = match list_archive_metas(&state2.db) {
            Ok(metas) => metas,
            Err(err) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Inlay reference scan failed: {err}")),
        };
        for meta in &metas {
            archived += 1;
            let cha_id = meta.get("chaId").and_then(|v| v.as_str()).unwrap_or("");
            let archived_at = meta.get("archivedAt").and_then(crate::hash::as_i64).unwrap_or(0);
            let mut refs = meta.get("inlayRefs").cloned().unwrap_or(Value::Null);
            let version = meta.get("inlayRefsVersion").and_then(|v| v.as_i64()).unwrap_or(0);
            if refs.as_object().is_none() {
                return err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("archive index lacks inlay references: {}", crate::archive::archive_row_id(cha_id, archived_at)),
                );
            }
            if version != INLAY_REFS_VERSION {
                if let Ok(Some((payload, _))) = decode_archive_payload(&state2.db, cha_id, archived_at) {
                    if let Some(chats) = payload.get("character").and_then(|c| c.get("chats")).and_then(|c| c.as_array()).cloned() {
                        let counted = add_inlay_ref_counts(&chats);
                        if counted.as_object().is_some() {
                            let mut next = meta.as_object().unwrap().clone();
                            next.insert("inlayRefs".into(), counted);
                            next.insert("inlayRefsVersion".into(), json!(INLAY_REFS_VERSION));
                            refs = next["inlayRefs"].clone();
                            let _ = state2.db.kv_set(
                                &archive_meta_key(cha_id, archived_at),
                                serde_json::to_string(&Value::Object(next)).unwrap().as_bytes(),
                            );
                        }
                    }
                }
            }
            if let Some(map) = refs.as_object() {
                for (id, count) in map {
                    let slot = ref_counts.entry(id.clone()).or_insert(json!(0));
                    *slot = json!(slot.as_i64().unwrap_or(0) + count.as_i64().unwrap_or(0));
                }
            }
        }
        Json(json!({
            "scannedAt": now_ms(),
            "totalMessages": total_messages,
            "refCounts": Value::Object(ref_counts),
            "sources": { "chats": chats, "archived": archived },
        }))
        .into_response()
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn inlays_compress_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if !session_cookie_ok(&state, &headers) && auth::check_auth(&state, &headers, false).is_err() {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    let session_guard = match auth::check_session_lock_only(&state, &headers, true, false, false) {
        Ok(guard) => guard,
        Err(fail) => return auth_resp(fail),
    };
    let compress_guard = match try_acquire_inlay_compress(&state) {
        Ok(guard) => guard,
        Err(resp) => return resp,
    };
    let quality = body.get("quality").and_then(|v| v.as_f64()).map(|q| q.round().clamp(1.0, 100.0) as u8).unwrap_or(85);
    let state2 = state.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(256);
    tokio::spawn(async move {
        let _session_guard = session_guard;
        let _compress_guard = compress_guard;
        let inlay_dir_list = state2.inlay_dir();
        let image_files = tokio::task::spawn_blocking(move || {
            inlay::list_inlay_files(&inlay_dir_list)
                .into_iter()
                .filter(|entry| COMPRESS_IMAGE_EXTS.contains(&entry.ext.as_str()))
                .filter(|entry| {
                    inlay::read_inlay_sidecar(&inlay_dir_list, &entry.id)
                        .map(|s| s.r#type == "image")
                        .unwrap_or(true)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        let total = image_files.len();
        let mut compressed = 0usize;
        let mut skipped = 0usize;
        let mut total_saved = 0i64;
        for (i, entry) in image_files.into_iter().enumerate() {
            let state_step = state2.clone();
            let saved_bytes = tokio::task::spawn_blocking(move || -> Option<i64> {
                let original = std::fs::read(&entry.file_path).ok()?;
                let img = inlay::decode_bounded_image(&original)?;
                let webp = inlay::encode_lossy_webp(&img, quality)?;
                if webp.is_empty() || (webp.len() as i64) >= original.len() as i64 {
                    return None;
                }
                let inlay_dir = state_step.inlay_dir();
                let info = inlay::read_inlay_sidecar(&inlay_dir, &entry.id)
                    .map(|s| json!({ "ext": "webp", "name": s.name, "type": s.r#type, "height": s.height, "width": s.width }))
                    .unwrap_or(json!({ "ext": "webp" }));
                inlay::write_inlay_file(&inlay_dir, &entry.id, "webp", &webp, Some(&info)).ok()?;
                let _ = state_step.db.kv_del(&format!("inlay_thumb/{}", entry.id));
                Some(original.len() as i64 - webp.len() as i64)
            })
            .await
            .ok()
            .flatten();
            if let Some(saved) = saved_bytes {
                total_saved += saved;
                compressed += 1;
            } else {
                skipped += 1;
            }
            if tx
                .send(format!(
                    "data: {}\n\n",
                    serde_json::to_string(&json!({ "type": "progress", "current": i + 1, "total": total, "compressed": compressed, "skipped": skipped, "totalSaved": total_saved })).unwrap()
                ))
                .await
                .is_err()
            {
                return;
            }
        }
        let _ = tx
            .send(format!(
                "data: {}\n\n",
                serde_json::to_string(&json!({ "type": "done", "total": total, "compressed": compressed, "skipped": skipped, "totalSaved": total_saved })).unwrap()
            ))
            .await;
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(|line| Ok::<bytes::Bytes, std::io::Error>(line.into()));
    let mut res = Response::new(Body::from_stream(stream));
    res.headers_mut().insert("content-type", HeaderValue::from_static("text/event-stream"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache"));
    res
}

// ── Character archive ────────────────────────────────────────────────────────

fn archive_result_response(result: Result<Value, ArchiveWriteResult>) -> Response {
    match result {
        Ok(stub) => Json(json!({ "ok": true, "stub": stub })).into_response(),
        Err(err) => {
            let mut body = json!({ "error": err.error, "code": err.code });
            if !err.chats.is_empty() {
                body.as_object_mut().unwrap().insert("chats".into(), json!(err.chats));
            }
            (StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), Json(body)).into_response()
        }
    }
}

async fn character_archive_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(cha_id): Path<String>, raw: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    if !is_archivable_cha_id(&cha_id) {
        return err_json_with(StatusCode::BAD_REQUEST, "Invalid character id", json!({ "code": "ARCHIVE_BAD_ID" }));
    }
    let body = match lenient_json(&headers, raw).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let accept_lost_chats = body.get("acceptLostChats").and_then(|v| v.as_bool()) == Some(true);
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        match tokio::task::spawn_blocking(move || {
            if let Err(fail) = flush_pending_db_unlocked(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            if let Err(fail) = load_db_cache_if_missing(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            let Some(db) = db_cache_view(&state2) else {
                return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
            };
            // server.cjs writeArchiveRow leaves fullChatStore alone: the next persist
            // rebuilds it from the database and the character drops out there.
            let result = write_archive_row(&state2, &db, &cha_id, accept_lost_chats);
            archive_result_response(result)
        })
        .await
        {
            Ok(resp) => resp,
            Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn character_archive_batch_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let Some(raw_ids) = body.get("chaIds").and_then(|v| v.as_array()) else {
        return err_json_with(StatusCode::BAD_REQUEST, &format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"), json!({ "code": "ARCHIVE_BAD_BATCH" }));
    };
    if raw_ids.is_empty() || raw_ids.len() > ARCHIVE_BATCH_MAX || raw_ids.iter().any(|v| !v.is_string()) {
        return err_json_with(StatusCode::BAD_REQUEST, &format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"), json!({ "code": "ARCHIVE_BAD_BATCH" }));
    }
    let cha_ids: Vec<String> = raw_ids.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    let unique: HashSet<&str> = cha_ids.iter().map(String::as_str).collect();
    if unique.len() != cha_ids.len() {
        return err_json_with(StatusCode::BAD_REQUEST, &format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"), json!({ "code": "ARCHIVE_BAD_BATCH" }));
    }
    let accept_lost_chats = body.get("acceptLostChats").and_then(|v| v.as_bool()) == Some(true);
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        match tokio::task::spawn_blocking(move || {
            if let Err(fail) = flush_pending_db_unlocked(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            if let Err(fail) = load_db_cache_if_missing(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            let Some(db) = db_cache_view(&state2) else {
                return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
            };
            let mut results = Vec::new();
            for cha_id in &cha_ids {
                if !is_archivable_cha_id(cha_id) {
                    results.push(json!({ "chaId": cha_id, "ok": false, "error": "Invalid character id", "code": "ARCHIVE_BAD_ID" }));
                    continue;
                }
                match write_archive_row(&state2, &db, cha_id, accept_lost_chats) {
                    Ok(stub) => results.push(json!({ "chaId": cha_id, "ok": true, "stub": stub })),
                    Err(err) => {
                        let mut entry = json!({ "chaId": cha_id, "ok": false, "error": err.error, "code": err.code });
                        if !err.chats.is_empty() {
                            entry.as_object_mut().unwrap().insert("chats".into(), json!(err.chats));
                        }
                        results.push(entry);
                    }
                }
            }
            Json(json!({ "ok": true, "results": results })).into_response()
        })
        .await
        {
            Ok(resp) => resp,
            Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn character_activate_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(cha_id): Path<String>, raw: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    if !is_archivable_cha_id(&cha_id) {
        return err_json_with(StatusCode::BAD_REQUEST, "Invalid character id", json!({ "code": "ARCHIVE_BAD_ID" }));
    }
    let body = match lenient_json(&headers, raw).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        match tokio::task::spawn_blocking(move || {
            if let Err(fail) = flush_pending_db_unlocked(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            if let Err(fail) = load_db_cache_if_missing(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            let Some(db) = db_cache_view(&state2) else {
                return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
            };
            if db
                .get("characters")
                .and_then(|c| c.as_array())
                .map(|chars| chars.iter().any(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id.as_str())))
                .unwrap_or(false)
            {
                return err_json_with(StatusCode::CONFLICT, "Character is already active", json!({ "code": "ARCHIVE_ALREADY_ACTIVE" }));
            }
            let requested = body.get("archivedAt").and_then(crate::hash::as_i64);
            let stub_archived = archived_stubs_of(&db).into_iter().find(|s| s.cha_id == cha_id).map(|s| s.archived_at);
            let archived_at = requested.or(stub_archived);
            let Some(archived_at) = archived_at.filter(|v| *v > 0) else {
                return err_json_with(StatusCode::NOT_FOUND, "Character is not deactivated", json!({ "code": "ARCHIVE_PAYLOAD_MISSING" }));
            };
            let decoded = match decode_archive_payload(&state2.db, &cha_id, archived_at) {
                Ok(Some((payload, _))) => payload,
                Ok(None) => return err_json_with(StatusCode::NOT_FOUND, "Deactivated character data is missing", json!({ "code": "ARCHIVE_PAYLOAD_MISSING" })),
                Err(err) => return err_json_with(StatusCode::BAD_REQUEST, &err, json!({ "code": "ARCHIVE_PAYLOAD_INVALID" })),
            };
            let mut full = decoded.get("character").cloned().unwrap_or(Value::Null);
            if full.get("characters").is_none() && full.is_object() {
                // Assign missing chat ids inline (backups::assign_missing_chat_ids).
                if let Some(chats) = full.get_mut("chats").and_then(|c| c.as_array_mut()) {
                    for chat in chats.iter_mut() {
                        let Some(obj) = chat.as_object_mut() else { continue };
                        let keep = obj.get("_stub").and_then(|v| v.as_bool()) == Some(true) || obj.get("id").and_then(|v| v.as_str()).is_some();
                        if !keep {
                            obj.insert("id".into(), json!(uuid::Uuid::new_v4().to_string()));
                        }
                    }
                }
            }
            let mut live_ids: HashSet<String> = HashSet::new();
            if let Some(chars) = db.get("characters").and_then(|c| c.as_array()) {
                for c in chars {
                    if let Some(id) = c.get("chaId").and_then(|v| v.as_str()) {
                        live_ids.insert(id.to_string());
                    }
                    if let Some(chats) = c.get("chats").and_then(|c| c.as_array()) {
                        for ch in chats {
                            if let Some(id) = ch.get("id").and_then(|v| v.as_str()) {
                                live_ids.insert(id.to_string());
                            }
                        }
                    }
                }
            }
            let mut own_ids: HashSet<String> = HashSet::new();
            own_ids.insert(cha_id.clone());
            if let Some(chats) = full.get_mut("chats").and_then(|c| c.as_array_mut()) {
                for chat in chats.iter_mut() {
                    let Some(obj) = chat.as_object_mut() else { continue };
                    let taken = obj.get("id").and_then(|v| v.as_str()).map(|id| live_ids.contains(id) || own_ids.contains(id)).unwrap_or(true);
                    if taken {
                        let next = uuid::Uuid::new_v4().to_string();
                        obj.insert("id".into(), json!(next));
                    }
                    if let Some(id) = obj.get("id").and_then(|v| v.as_str()) {
                        own_ids.insert(id.to_string());
                    }
                }
            }
            ensure_chat_store(&state2);
            state2.chat_store.forget_character(&cha_id);
            if let Some(chats) = full.get("chats").and_then(|c| c.as_array()).cloned() {
                for chat in chats {
                    if chat.get("_stub").and_then(|v| v.as_bool()) == Some(true) || chat.get("message").and_then(|m| m.as_array()).is_none() {
                        continue;
                    }
                    if let Some(id) = chat.get("id").and_then(|v| v.as_str()) {
                        state2.chat_store.set_chat(&cha_id, id, chat.clone());
                    }
                }
            }
            state2.chat_store.remember_activation(&cha_id, json!(archived_at));
            let client_view = strip_for_client(&state2, &json!({ "characters": [full] }), true);
            let character = client_view.get("characters").and_then(|c| c.as_array()).and_then(|a| a.first()).cloned().unwrap_or(json!({}));
            Json(json!({ "ok": true, "character": normalize_json(&character) })).into_response()
        })
        .await
        {
            Ok(resp) => resp,
            Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn character_archived_inline_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let _patch_guard = state.patch_lock.lock().await;
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || {
        let _ = flush_pending_db_unlocked(&state2);
        let view = db_cache_view(&state2);
        let stubs: Vec<Value> = view.as_deref().map(archived_stubs_of).unwrap_or_default().into_iter().map(|s| json!({ "chaId": s.cha_id, "name": s.name, "archivedAt": s.archived_at, "stub": s.stub })).collect();
        let mut shell = json!({ "characters": [], "nodeOnlyArchivedCharacters": stubs });
        if let Err(err) = inline_archived_characters(&state2, &mut shell) {
            if err.contains("missing") {
                return err_json_with(StatusCode::CONFLICT, &err, json!({ "code": "ARCHIVE_PAYLOAD_MISSING" }));
            }
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &err);
        }
        let characters = shell.get("characters").cloned().unwrap_or(Value::Null);
        let out = json!({ "characters": characters });
        let mut res = Response::new(Body::from(encode_risu_save_legacy(&out)));
        res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
        res
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

async fn character_archive_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(cha_id): Path<String>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    if !is_archivable_cha_id(&cha_id) {
        return err_json_with(StatusCode::BAD_REQUEST, "Invalid character id", json!({ "code": "ARCHIVE_BAD_ID" }));
    }
    match tokio::spawn(async move {
        let _session_guard = _session_guard;
        let _patch_guard = state.patch_lock.lock().await;
        if let Some(resp) = import_gate(&state) {
            return resp;
        }
        let state2 = state.clone();
        match tokio::task::spawn_blocking(move || {
            if let Err(fail) = flush_pending_db_unlocked(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            if let Err(fail) = load_db_cache_if_missing(&state2) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
            }
            let Some(db) = db_cache_view(&state2) else {
                return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
            };
            if db
                .get("characters")
                .and_then(|c| c.as_array())
                .map(|chars| chars.iter().any(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id.as_str())))
                .unwrap_or(false)
            {
                return err_json_with(StatusCode::CONFLICT, "Character is active", json!({ "code": "ARCHIVE_ALREADY_ACTIVE" }));
            }
            let payload_keys = list_archive_payload_keys_for(&state2.db, &cha_id);
            let meta_keys = state2.db.kv_list(&format!("{ARCHIVE_META_PREFIX}{cha_id}/")).unwrap_or_default();
            let bytes: u64 = payload_keys.iter().map(|key| state2.db.kv_size(key).unwrap_or(0)).fold(0u64, u64::saturating_add);
            if let Err(err) = state2.db.with(|c| {
                let tx = c.transaction()?;
                {
                    let mut del_manifest = tx.prepare_cached("DELETE FROM manifest_chunks WHERE manifest_key = ?1")?;
                    let mut del_kv = tx.prepare_cached("DELETE FROM kv WHERE key = ?1")?;
                    for key in &payload_keys {
                        del_manifest.execute(rusqlite::params![key])?;
                        del_kv.execute(rusqlite::params![key])?;
                    }
                    for key in &meta_keys {
                        del_kv.execute(rusqlite::params![key])?;
                    }
                }
                tx.commit()?;
                Ok(())
            }) {
                return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Archive delete failed: {err}"));
            }
            Json(json!({ "ok": true, "deleted": payload_keys.len(), "metas": meta_keys.len(), "bytes": bytes })).into_response()
        })
        .await
        {
            Ok(resp) => resp,
            Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    }
}

// ── Public endpoints ─────────────────────────────────────────────────────────

async fn public_stats_route(State(state): State<Arc<AppState>>) -> Response {
    if public_stats_disabled() {
        return Json(json!({ "disabled": true })).into_response();
    }
    let resp = state
        .client
        .get(public_stats_url())
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await;
    let Ok(resp) = resp else {
        return err_json(StatusCode::BAD_GATEWAY, "fetch failed");
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    if !status.is_success() {
        return err_json(status, "upstream error");
    }
    match read_reqwest_json_bounded(resp, MAX_PUBLIC_JSON_BYTES).await {
        Some(data) if data.is_object() => Json(data).into_response(),
        Some(_) | None => err_json(StatusCode::BAD_GATEWAY, "fetch failed"),
    }
}

fn supporters_url() -> String {
    replace_trailing_check(&update_check_url(), "/supporters")
}

fn supporter_name_url() -> String {
    replace_trailing_check(&update_check_url(), "/patreon/name")
}

async fn supporters_route(State(state): State<Arc<AppState>>) -> Response {
    if update_check_disabled() {
        return Json(json!({ "disabled": true, "supporters": [], "tiers": [] })).into_response();
    }
    {
        let cache = state.supporters_cache.lock().await;
        if let Some(data) = cache.1.as_ref() {
            if cache.0 > now_ms() {
                return Json(data.clone()).into_response();
            }
        }
    }
    let resp = state
        .client
        .get(supporters_url())
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await;
    let Ok(resp) = resp else {
        return err_json(StatusCode::BAD_GATEWAY, "fetch failed");
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    if !status.is_success() {
        return err_json(status, "upstream error");
    }
    let Some(mut data) = read_reqwest_json_bounded(resp, MAX_PUBLIC_JSON_BYTES).await else {
        return err_json(StatusCode::BAD_GATEWAY, "fetch failed");
    };
    let Some(map) = data.as_object_mut() else {
        return err_json(StatusCode::BAD_GATEWAY, "fetch failed");
    };
    map.insert("nameUrl".into(), json!(supporter_name_url()));
    *state.supporters_cache.lock().await = (now_ms() + 60_000, Some(data.clone()));
    Json(data).into_response()
}

async fn update_check_route(State(state): State<Arc<AppState>>, query: RawQuery) -> Response {
    let version = current_version(&state);
    let deployment = deployment_type(&state);
    if update_check_disabled() {
        return Json(json!({ "currentVersion": version, "hasUpdate": false, "severity": "none", "disabled": true, "deploymentType": deployment, "canSelfUpdate": false })).into_response();
    }
    let lang = httpx::query_param_of(&query, "lang");
    let instance_id = state.instance_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let url = build_update_check_url(
        &update_check_url(),
        &version,
        &deployment,
        &node_platform_arch(),
        &instance_id,
        lang.as_deref(),
    );
    let resp = match url {
        Some(url) => state
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .header("user-agent", format!("RisuAI-Server/{version}"))
            .send()
            .await
            .ok(),
        None => None,
    };
    let upstream_ok = match resp {
        Some(r) if r.status().is_success() => read_reqwest_json_bounded(r, MAX_PUBLIC_JSON_BYTES).await.filter(Value::is_object),
        _ => None,
    };
    let mut response = upstream_ok
        .unwrap_or_else(|| json!({ "currentVersion": version, "hasUpdate": false, "severity": "none" }));
    if let Some(map) = response.as_object_mut() {
        map.insert("deploymentType".into(), json!(deployment));
        // Release authenticity is not verified, so self-update stays off even when
        // an update is available (server.cjs update-check, securityHardening.test.ts).
        map.insert("canSelfUpdate".into(), json!(false));
    }
    Json(response).into_response()
}

/// server.cjs refuses self-update outright: release archives carry no
/// authenticity verification yet, so none of them may be downloaded.
async fn self_update_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    err_json(
        StatusCode::SERVICE_UNAVAILABLE,
        "Automatic updates are unavailable until release authenticity verification is supported. Install updates manually.",
    )
}

fn public_stats_url() -> String {
    replace_trailing_check(&update_check_url(), "/api/public-stats")
}

// ── Tunnel ───────────────────────────────────────────────────────────────────

fn node_platform_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

async fn tunnel_status_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let status = state.tunnel_status.load(Ordering::SeqCst);
    Json(json!({
        "disabled": tunnel_disabled(),
        "status": tunnel_status_label(status),
        "url": state.tunnel_url.lock().await.clone(),
        "error": state.tunnel_error.lock().await.clone(),
        "platform": node_platform_name(),
        "lanUrls": lan_urls(&state),
    }))
    .into_response()
}

fn tunnel_status_label(status: u8) -> &'static str {
    match status {
        1 => "starting",
        2 => "running",
        3 => "error",
        4 => "downloading",
        _ => "off",
    }
}

/// server.cjs startTunnelProcess: an HTTPS listener needs `--no-tls-verify`
/// and an https:// loopback URL, plain HTTP a plain http:// URL.
pub fn cloudflared_tunnel_args(port: u16, is_https: bool) -> Vec<String> {
    if is_https {
        vec!["tunnel".into(), "--no-tls-verify".into(), "--url".into(), format!("https://localhost:{port}")]
    } else {
        vec!["tunnel".into(), "--url".into(), format!("http://localhost:{port}")]
    }
}

async fn tunnel_start_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if tunnel_disabled() {
        return err_json(StatusCode::FORBIDDEN, "Tunnel is disabled via RISU_TUNNEL_DISABLED");
    }
    let _tunnel_guard = state.tunnel_lock.lock().await;
    let current = state.tunnel_status.load(Ordering::SeqCst);
    if matches!(current, 1 | 2) {
        return err_json(StatusCode::CONFLICT, &format!("Tunnel is already {}", tunnel_status_label(current)));
    }
    let port = { let p = state.port.load(std::sync::atomic::Ordering::Relaxed); if p > 0 { p } else { DEFAULT_PORT } };
    let bin_name = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
    let app_bin = app_root_dir(&state).join("bin").join(bin_name);
    let cwd_bin = std::env::current_dir().ok().map(|d| d.join("bin").join(bin_name));
    let save_bin = state.save_dir.join("bin").join(bin_name);
    let cf = if app_bin.is_file() {
        Some(app_bin)
    } else if cwd_bin.as_ref().is_some_and(|p| p.is_file()) {
        cwd_bin
    } else if save_bin.is_file() {
        Some(save_bin)
    } else {
        which_cloudflared()
    };
    // An unverified cloudflared is never downloaded automatically (server.cjs:9844).
    let Some(cf) = cf else {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Install cloudflared manually before starting a tunnel.");
    };
    let my_gen = state.tunnel_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let args = cloudflared_tunnel_args(port, state.is_https.load(Ordering::Relaxed));
    let child = tokio::process::Command::new(&cf)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        state.tunnel_status.store(3, Ordering::SeqCst);
        *state.tunnel_url.lock().await = None;
        *state.tunnel_error.lock().await = Some("cloudflared spawn failed".into());
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "cloudflared spawn failed");
    };
    state.tunnel_status.store(1, Ordering::SeqCst);
    *state.tunnel_url.lock().await = None;
    *state.tunnel_error.lock().await = None;
    if let Some(stderr) = child.stderr.take() {
        let state3 = state.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            static TRYCLOUDFLARE_URL_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
            let url_re = TRYCLOUDFLARE_URL_RE.get_or_init(|| regex::Regex::new(r"https://[a-zA-Z0-9-]+\.trycloudflare\.com\b").unwrap());
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if state3.tunnel_gen.load(Ordering::SeqCst) != my_gen {
                    break;
                }
                if let Some(m) = url_re.find(&line) {
                    let _guard = state3.tunnel_lock.lock().await;
                    if state3.tunnel_gen.load(Ordering::SeqCst) == my_gen
                        && state3.tunnel_status.load(Ordering::SeqCst) == 1
                    {
                        *state3.tunnel_url.lock().await = Some(m.as_str().to_string());
                        state3.tunnel_status.store(2, Ordering::SeqCst);
                    }
                }
            }
        });
    }
    *state.tunnel_child.lock().await = Some(child);
    let state_timeout = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        let _guard = state_timeout.tunnel_lock.lock().await;
        if state_timeout.tunnel_gen.load(Ordering::SeqCst) == my_gen
            && state_timeout.tunnel_status.load(Ordering::SeqCst) == 1
        {
            state_timeout.tunnel_gen.fetch_add(1, Ordering::SeqCst);
            state_timeout.tunnel_status.store(3, Ordering::SeqCst);
            *state_timeout.tunnel_url.lock().await = None;
            *state_timeout.tunnel_error.lock().await = Some("Cloudflare tunnel failed to return a URL within 30s".into());
            if let Some(c) = state_timeout.tunnel_child.lock().await.take() {
                terminate_tunnel_child(c).await;
            }
        }
    });
    let state2 = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let _tunnel_guard = state2.tunnel_lock.lock().await;
            if state2.tunnel_gen.load(Ordering::SeqCst) != my_gen {
                break;
            }
            let mut guard = state2.tunnel_child.lock().await;
            let Some(mut child) = guard.take() else { break };
            let exited = match child.try_wait() {
                Ok(Some(status)) => Ok(Some(status)),
                Ok(None) => Ok(None),
                Err(err) => Err(format!("cloudflared wait failed: {err}")),
            };
            match exited {
                Ok(None) => *guard = Some(child),
                Ok(Some(status)) => {
                    drop(child);
                    drop(guard);
                    if state2.tunnel_gen.load(Ordering::SeqCst) == my_gen {
                        if matches!(state2.tunnel_status.load(Ordering::SeqCst), 1 | 2) {
                            state2.tunnel_status.store(3, Ordering::SeqCst);
                            *state2.tunnel_error.lock().await = Some(format!("cloudflared exited unexpectedly ({:?})", status.code()));
                        }
                        *state2.tunnel_url.lock().await = None;
                    }
                    break;
                }
                Err(err) => {
                    drop(child);
                    drop(guard);
                    if state2.tunnel_gen.load(Ordering::SeqCst) == my_gen {
                        state2.tunnel_status.store(3, Ordering::SeqCst);
                        *state2.tunnel_error.lock().await = Some(err);
                        *state2.tunnel_url.lock().await = None;
                    }
                    break;
                }
            }
        }
    });
    Json(json!({ "status": "starting" })).into_response()
}

fn which_cloudflared() -> Option<std::path::PathBuf> {
    let bin_name = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

async fn terminate_tunnel_child(mut child: tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        const SIGTERM: i32 = 15;
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        if let Ok(pid_i32) = i32::try_from(pid) {
            unsafe {
                kill(pid_i32, SIGTERM);
            }
        }
        if tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await;
        }
        return;
    }
    let _ = child.start_kill();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
}

pub async fn stop_tunnel_pub(state: &AppState) {
    let _tunnel_guard = state.tunnel_lock.lock().await;
    state.tunnel_gen.fetch_add(1, Ordering::SeqCst);
    state.tunnel_status.store(0, Ordering::SeqCst);
    *state.tunnel_url.lock().await = None;
    *state.tunnel_error.lock().await = None;
    let child = state.tunnel_child.lock().await.take();
    if let Some(child) = child {
        terminate_tunnel_child(child).await;
    }
}

async fn tunnel_stop_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    stop_tunnel_pub(&state).await;
    Json(json!({ "status": "off" })).into_response()
}

// ── Risu account import ──────────────────────────────────────────────────────

async fn risu_account_config_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    Json(state.account_import.config()).into_response()
}

async fn risu_account_status_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    Json(state.account_import.status().await).into_response()
}

fn account_error(error: &risu_account::AccountError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_REQUEST);
    err_json_with(status, &error.message, json!({ "error": error.message, "code": error.code }))
}

async fn risu_account_prepare_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: true , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let token = body.get("token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let id = body.get("id").and_then(|v| v.as_str()).map(str::to_string);
    match state.account_import.prepare(token, id).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => account_error(&error),
    }
}

async fn risu_account_download_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: true , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    match state.account_import.start_download().await {
        Ok(value) => Json(value).into_response(),
        Err(error) => account_error(&error),
    }
}

async fn risu_account_apply_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: true , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    match state.account_import.start_apply().await {
        Ok(value) => Json(value).into_response(),
        Err(error) => account_error(&error),
    }
}

async fn risu_account_cancel_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: true , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    match state.account_import.cancel().await {
        Ok(value) => Json(value).into_response(),
        Err(error) => account_error(&error),
    }
}

// ── Build app ────────────────────────────────────────────────────────────────

/// Mirror server.cjs authenticatedBody/public-parser split (1485-1595):
/// JSON/text routes run with a 100 MB cap only when a valid `risu-auth` JWT
/// is present; everything else (unauthenticated JSON, `/hub-proxy/*`) is
/// capped at 1 MiB. Oversized requests are answered with 413 JSON after the
/// remaining frames are drained (bounded), so HTTP/1.1 clients read the 413
/// cleanly instead of hitting write EPIPE. Chunked bodies (no Content-Length)
/// are enforced while streaming and only replayed to the router when within
/// the cap.
async fn body_limit_middleware(State(state): State<Arc<AppState>>, req: Request, next: axum::middleware::Next) -> Response {
    use http_body_util::BodyExt;
    const PUBLIC_LIMIT: u64 = 1024 * 1024;
    let path = req.uri().path();
    let hub = path.starts_with("/hub-proxy/");
    let large_binary = !hub
        && (httpx::wants_raw(path)
            || path == "/api/backup/import"
            || path == "/api/migrate/save-folder/upload");
    if large_binary {
        return next.run(req).await;
    }
    let authenticated = !hub && auth::check_auth_quiet(&state, req.headers());
    let limit = if authenticated { httpx::JSON_LIMIT as u64 } else { PUBLIC_LIMIT };
    let drain_ceiling = 3 * httpx::JSON_LIMIT as u64;
    let mut parsed_content_length: Option<u64> = None;
    for value in req.headers().get_all(header::CONTENT_LENGTH) {
        let Ok(raw) = value.to_str() else {
            return err_json(StatusCode::BAD_REQUEST, "Invalid Content-Length header");
        };
        let Ok(len) = raw.trim().parse::<u64>() else {
            return err_json(StatusCode::BAD_REQUEST, "Invalid Content-Length header");
        };
        if let Some(prev) = parsed_content_length {
            if prev != len {
                return err_json(StatusCode::BAD_REQUEST, "Conflicting Content-Length headers");
            }
        }
        parsed_content_length = Some(len);
    }
    if let Some(len) = parsed_content_length {
        if len > limit {
            // Drain frames without buffering (bounded) so fetch/undici gets 413 cleanly.
            drain_bounded(req.into_body(), drain_ceiling).await;
            return payload_too_large_response();
        }
        return next.run(req).await;
    }
    // Only POST/PUT/PATCH carry request bodies here; GETs (incl. WS upgrades)
    // are never rebuilt from buffered frames.
    if !matches!(*req.method(), axum::http::Method::POST | axum::http::Method::PUT | axum::http::Method::PATCH) {
        return next.run(req).await;
    }
    // Chunked transfer: enforce the cap while buffering the frames.
    let (parts, body) = req.into_parts();
    let mut buf: Vec<u8> = Vec::new();
    let mut body = body;
    let mut over_limit = false;
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else { break };
        if let Some(data) = frame.data_ref() {
            if (buf.len() as u64).saturating_add(data.len() as u64) > limit {
                over_limit = true;
                break;
            }
            buf.extend_from_slice(data);
        }
    }
    if over_limit {
        drain_bounded(body, drain_ceiling).await;
        return payload_too_large_response();
    }
    next.run(axum::extract::Request::from_parts(parts, Body::from(buf))).await
}

fn with_connection_close(mut res: Response) -> Response {
    res.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
    res
}

fn payload_too_large_response() -> Response {
    with_connection_close(err_json(StatusCode::PAYLOAD_TOO_LARGE, "request entity too large"))
}

pub(crate) async fn drain_bounded(body: Body, ceiling: u64) {
    use http_body_util::BodyExt;
    use std::time::{Duration, Instant};
    const IDLE_TIMEOUT: Duration = Duration::from_millis(50);
    const TOTAL_TIMEOUT: Duration = Duration::from_secs(2);
    let mut body = body;
    let mut drained = 0u64;
    let deadline = Instant::now() + TOTAL_TIMEOUT;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let wait = remaining.min(IDLE_TIMEOUT);
        match tokio::time::timeout(wait, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    drained += data.len() as u64;
                    if drained > ceiling {
                        break;
                    }
                }
            }
            _ => break,
        }
    }
}

/// Mirror server.cjs `shouldCompress`: skip already-compressed media and
/// real-time streaming responses (SSE, NDJSON heartbeats).
#[derive(Clone, Copy)]
struct ShouldCompress;

impl tower_http::compression::Predicate for ShouldCompress {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        if response.headers().contains_key(header::CONTENT_ENCODING) {
            return false;
        }
        if response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("no-transform"))
        {
            return false;
        }
        let ct = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ct.contains("text/event-stream")
            || ct.starts_with("image/")
            || ct.starts_with("video/")
            || ct.starts_with("audio/")
        {
            return false;
        }
        if let Some(len) = response.body().size_hint().exact() {
            if len < 1024 {
                return false;
            }
        }
        true
    }
}

pub fn build_app(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/api/termux-notify", routing::post(termux_notify))
        .route("/api/test_auth", routing::get(test_auth))
        .route("/api/login", routing::post(login))
        .route("/api/token/refresh", routing::post(token_refresh))
        .route("/api/session/lock-status", routing::get(session_lock_status))
        .route("/api/session/claim", routing::post(session_claim))
        .route("/api/session", routing::post(session_post))
        .route("/api/asset/{hex}", routing::get(asset_handler))
        .route("/api/crypto", routing::post(crypto_route))
        .route("/api/model-preset/google-service-account/token", routing::post(google_token_route))
        .route("/api/set_password", routing::post(set_password))
        .route("/api/read", routing::get(read_route))
        .route("/api/write", routing::post(write_route))
        .route("/api/patch", routing::post(patch_route))
        .route("/api/db/flush", routing::post(db_flush_route))
        .route("/api/remove", routing::get(remove_route))
        .route("/api/list", routing::get(list_route))
        .route("/api/logs", routing::get(logs_get_route).post(logs_post_route).delete(logs_delete_route))
        .route("/api/request-logs", routing::get(request_logs_get_route).post(request_logs_post_route).delete(request_logs_delete_route))
        .route("/api/request-logs/usage", routing::get(request_logs_usage_route))
        .route("/api/request-logs/stats", routing::get(request_logs_stats_route))
        .route("/api/request-logs/{id}", routing::get(request_logs_get_one_route))
        .route("/api/plugin-storage/index", routing::get(plugin_storage_index_route))
        .route("/api/plugin-storage/all", routing::get(plugin_storage_all_route))
        .route("/api/inlays/references", routing::get(inlay_references_route))
        .route("/api/inlays/compress", routing::post(inlays_compress_route))
        .route("/api/inlays/path", routing::get(inlay_path_get_route).put(inlay_path_put_route))
        .route("/api/asset-manifests/stats", routing::get(manifests_stats_route))
        .route("/api/asset-manifests/resolve", routing::post(manifests_resolve_route))
        .route("/api/asset-manifests/owner/{kind}/{owner_id}", routing::get(manifests_owner_get_route).patch(manifests_owner_patch_route))
        .route("/api/asset-manifests/{manifest_id}", routing::get(manifests_page_route))
        .route("/api/assets/bulk-read", routing::post(bulk_read_route))
        .route("/api/assets/bulk-write", routing::post(bulk_write_route))
        .route("/api/chat-content/{cha_id}/{chat_index}", routing::get(chat_content_get_route).post(chat_content_post_route))
        .route("/api/public-stats", routing::get(public_stats_route))
        .route("/api/supporters", routing::get(supporters_route))
        .route("/api/update-check", routing::get(update_check_route))
        .route("/api/self-update", routing::post(self_update_route))
        .route("/api/tunnel/status", routing::get(tunnel_status_route))
        .route("/api/tunnel/start", routing::post(tunnel_start_route))
        .route("/api/tunnel/stop", routing::post(tunnel_stop_route))
        .route("/api/risu-account/config", routing::get(risu_account_config_route))
        .route("/api/risu-account/status", routing::get(risu_account_status_route))
        .route("/api/risu-account/prepare", routing::post(risu_account_prepare_route))
        .route("/api/risu-account/download", routing::post(risu_account_download_route))
        .route("/api/risu-account/apply", routing::post(risu_account_apply_route))
        .route("/api/risu-account/cancel", routing::post(risu_account_cancel_route))
        .route("/api/migrate/save-folder/scan", routing::post(migrate_scan_route))
        .route("/api/migrate/save-folder/execute", routing::post(migrate_execute_route))
        .route("/api/migrate/save-folder/upload", routing::post(migrate_upload_route))
        .route("/api/migrate/save-folder/cleanup/scan", routing::post(migrate_cleanup_scan_route))
        .route("/api/migrate/save-folder/cleanup/execute", routing::post(migrate_cleanup_execute_route))
        .route("/api/characters/archive-batch", routing::post(character_archive_batch_route))
        .route("/api/characters/archived/inline", routing::get(character_archived_inline_route))
        .route("/api/characters/{cha_id}/archive", routing::post(character_archive_route).delete(character_archive_delete_route))
        .route("/api/characters/{cha_id}/activate", routing::post(character_activate_route))
        .route("/api/backup/export/settings-estimate", routing::get(settings_estimate_route))
        .route("/api/backup/import", routing::post(import_route))
        .route("/api/backup/import/prepare", routing::post(prepare_import_route))
        .route("/api/backup/boot-reminder", routing::get(boot_reminder_get_route).put(boot_reminder_put_route))
        .route("/api/backup/server/path", routing::get(backup_server_path_get_route).put(backup_server_path_put_route))
        .route("/api/backup/server/list", routing::get(backup_server_list_route))
        .route("/api/backup/server/save", routing::post(backup_server_save_route))
        .route("/api/backup/server/restore", routing::post(backup_server_restore_route))
        .route("/api/backup/server/{filename}", routing::delete(backup_server_delete_route))
        .route("/api/db/stats", routing::get(db_stats_route))
        .route("/api/db/stats/modules", routing::get(db_stats_modules_route))
        .route("/api/db/stats/characters", routing::get(db_stats_characters_route))
        .route("/api/db/chunks/gc", routing::post(db_chunks_gc_route))
        .route("/api/db/optimize", routing::post(db_optimize_route))
        .route("/api/db/wal-checkpoint", routing::post(db_wal_checkpoint_route))
        .route("/api/db/snapshots", routing::get(db_snapshots_route).delete(db_snapshot_delete_route))
        .route("/api/db/snapshots/limits", routing::get(db_snapshot_limits_route).put(db_snapshot_limits_put_route))
        .route("/api/db/snapshots/restore", routing::post(db_snapshot_restore_route))
        .route("/api/db/assets/purge-orphans", routing::post(db_assets_purge_route))
        .route("/api/db/assets/auto-sweep", routing::post(db_assets_auto_sweep_route))
        .route("/api/db/archive/purge-orphans", routing::post(db_archive_purge_route))
        .route("/api/model-jobs", routing::post(model_jobs::create_model_job_route).get(model_jobs::list_model_jobs_route))
        .route("/api/model-jobs/{id}/claim", routing::post(model_jobs::claim_model_job_route))
        .route("/api/model-jobs/{id}", routing::get(model_jobs::get_model_job_route).delete(model_jobs::delete_model_job_route))
        .route("/api/pending-sends", routing::post(model_jobs::create_pending_send_route).get(model_jobs::list_pending_sends_route))
        .route("/api/pending-sends/{chat_id}/generations/claim", routing::post(model_jobs::claim_pending_send_generation_route))
        .route("/api/pending-sends/{chat_id}/generations", routing::delete(model_jobs::delete_pending_send_generation_route))
        .route("/api/pending-sends/{chat_id}/claim", routing::post(model_jobs::claim_pending_send_route))
        .route("/api/pending-sends/{chat_id}", routing::delete(model_jobs::delete_pending_send_route))
        .route("/proxy-stream-jobs", routing::post(crate::proxy_stream::create_proxy_stream_job_route))
        .route("/proxy-stream-jobs/{job_id}", routing::delete(crate::proxy_stream::delete_proxy_stream_job));

    let proxy = crate::proxy_stream::reverse_proxy;
    let hub = crate::proxy_stream::hub_proxy;
    let compressed = Router::new()
        .route("/healthz", routing::get(healthz_route))
        .route("/", routing::get(index_handler))
        .merge(api)
        .fallback(static_handler)
        .layer(tower_http::compression::CompressionLayer::new().gzip(true).compress_when(ShouldCompress));
    let uncompressed = Router::new()
        .route("/proxy", routing::any(proxy))
        .route("/proxy2", routing::any(proxy))
        .route("/hub-proxy/{*rest}", routing::any(hub))
        .route("/hub-proxy/", routing::any(hub))
        .route("/api/backup/export", routing::get(export_backup_route))
        .route("/api/backup/server/download/{filename}", routing::get(backup_server_download_route))
        .route("/api/model-jobs/{id}/stream", routing::get(model_jobs::model_job_stream_route))
        .route("/api/model-jobs/{id}/ws", routing::get(model_jobs::model_job_ws_route))
        .route("/proxy-stream-jobs/{job_id}/ws", routing::get(crate::proxy_stream::proxy_stream_ws));
    uncompressed
        .merge(compressed)
        .layer(axum::middleware::from_fn_with_state(state.clone(), body_limit_middleware))
        .layer(axum::middleware::from_fn_with_state(state.clone(), global_rate_limit_middleware))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    static TEST_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempRoot(PathBuf);
    impl TempRoot {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "pocketrisu-routes-unit-{label}-{}-{}",
                std::process::id(),
                TEST_DIR_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn build_update_check_url_encodes_params_and_clips_lang() {
        let built = build_update_check_url(
            "https://worker.example/check",
            "1.19.0",
            "git",
            "darwin-arm64",
            "inst-123",
            Some("ko&evil=1#frag 0123456789"),
        )
        .expect("url should build");
        let parsed = url::Url::parse(&built).unwrap();
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(params.get("v").map(String::as_str), Some("1.19.0"));
        assert_eq!(params.get("d").map(String::as_str), Some("git"));
        assert_eq!(params.get("os").map(String::as_str), Some("darwin-arm64"));
        assert_eq!(params.get("id").map(String::as_str), Some("inst-123"));
        assert_eq!(params.get("l").map(String::as_str), Some("ko&evil=1#frag 0"));
        assert!(!params.contains_key("evil"));
        assert!(parsed.fragment().is_none());

        let no_lang = build_update_check_url(
            "https://worker.example/check",
            "0.0.0",
            "unknown",
            "linux-x64",
            "id-1",
            Some(""),
        )
        .unwrap();
        assert!(!no_lang.contains("&l="));
    }

    #[test]
    fn current_version_and_deployment_type_follow_node_rules() {
        let root = TempRoot::new("markers");
        assert_eq!(current_version_from(&root.0), "0.0.0");

        std::fs::write(root.0.join("package.json"), r#"{"name":"pocketrisu","version":"1.19.0"}"#).unwrap();
        assert_eq!(current_version_from(&root.0), "1.19.0");

        if std::env::var_os("POCKETRISU_DEPLOYMENT_TYPE").is_none() {
            assert_eq!(deployment_type_from(&root.0), if std::path::Path::new("/.dockerenv").exists() { "docker" } else { "unknown" });
            std::fs::create_dir(root.0.join(".git")).unwrap();
            assert_eq!(deployment_type_from(&root.0), "git");
            std::fs::write(root.0.join(".portable"), "").unwrap();
            assert_eq!(deployment_type_from(&root.0), "portable");
        }
    }

    #[test]
    fn replace_trailing_check_only_rewrites_terminal_check_segment() {
        assert_eq!(
            replace_trailing_check("https://risu-update-worker.nodridan.workers.dev/check", "/api/public-stats"),
            "https://risu-update-worker.nodridan.workers.dev/api/public-stats"
        );
        assert_eq!(
            replace_trailing_check("https://example.com/check/custom", "/api/public-stats"),
            "https://example.com/check/custom"
        );
    }

    #[test]
    fn lan_urls_respects_bound_host_and_https_scheme() {
        let ifaces = vec![
            "127.0.0.1".parse().unwrap(),
            "192.168.1.42".parse().unwrap(),
            "192.168.1.42".parse().unwrap(),
            "fe80::1".parse().unwrap(),
        ];
        assert!(lan_urls_for(16177, false, Some("127.0.0.1".parse().unwrap()), &ifaces).is_empty());
        assert!(lan_urls_for(16177, true, Some("::1".parse().unwrap()), &ifaces).is_empty());
        assert_eq!(
            lan_urls_for(16177, true, Some("10.0.0.5".parse().unwrap()), &ifaces),
            vec!["https://10.0.0.5:16177"]
        );
        assert_eq!(
            lan_urls_for(8443, true, Some("fd00::5".parse().unwrap()), &ifaces),
            vec!["https://[fd00::5]:8443"]
        );
        assert_eq!(
            lan_urls_for(16177, true, Some("0.0.0.0".parse().unwrap()), &ifaces),
            vec!["https://192.168.1.42:16177"]
        );
    }

    fn build_test_zip(entries: &[(&str, &[u8], zip::CompressionMethod)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for &(name, data, method) in entries {
            let options = zip::write::SimpleFileOptions::default().compression_method(method);
            writer.start_file(name, options).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip").into_inner()
    }

    #[test]
    fn extract_migrate_zip_reads_deflated_and_stored_hex_entries() {
        let db_name = format!("save/{}", httpx::string_to_hex("database/database.bin"));
        let asset_name = httpx::string_to_hex("assets/a.png");
        let reserved_name = httpx::string_to_hex("config/boot-backup-reminder");
        let empty_name = httpx::string_to_hex("assets/empty.bin");
        let zip_bytes = build_test_zip(&[
            (&db_name, b"db-payload", zip::CompressionMethod::Deflated),
            (&asset_name, b"png-bytes", zip::CompressionMethod::Stored),
            ("README.txt", b"ignored", zip::CompressionMethod::Deflated),
            (&reserved_name, b"secret-cfg", zip::CompressionMethod::Deflated),
            (&empty_name, b"", zip::CompressionMethod::Stored),
        ]);

        let entries = extract_migrate_zip_entries(&zip_bytes, 1024 * 1024).expect("extract zip");
        assert_eq!(
            entries,
            vec![
                ("database/database.bin".to_string(), b"db-payload".to_vec()),
                ("assets/a.png".to_string(), b"png-bytes".to_vec()),
            ]
        );
    }

    #[test]
    fn extract_migrate_zip_rejects_oversized_decompressed_payload() {
        let db_name = httpx::string_to_hex("database/database.bin");
        let payload = vec![b'A'; 256];
        let zip_bytes = build_test_zip(&[(&db_name, &payload, zip::CompressionMethod::Deflated)]);

        let err = extract_migrate_zip_entries(&zip_bytes, 64).expect_err("must reject oversized");
        assert_eq!(err, "Decompressed zip exceeds max allowed size");
    }

    #[test]
    fn extract_migrate_zip_bounds_read_to_remaining_plus_one() {
        let first_name = httpx::string_to_hex("assets/first.bin");
        let bomb_name = httpx::string_to_hex("database/database.bin");
        let first_payload = vec![b'X'; 48];
        let bomb_payload = vec![0u8; 4 * 1024 * 1024];
        let zip_bytes = build_test_zip(&[
            (&first_name, &first_payload, zip::CompressionMethod::Stored),
            (&bomb_name, &bomb_payload, zip::CompressionMethod::Deflated),
        ]);

        // Verify the bounded reader stops at remaining + 1 bytes instead of inflating the full entry.
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&zip_bytes)).expect("open zip");
        let bomb_file = archive.by_index(1).expect("open bomb entry");
        let remaining = 64u64 - first_payload.len() as u64;
        let bounded = read_bounded_zip_entry(bomb_file, remaining).expect("bounded read");
        assert_eq!(bounded.len(), (remaining + 1) as usize);
        assert!(
            bounded.capacity() < 4096,
            "bounded buffer over-allocated: {}",
            bounded.capacity()
        );

        // Verify cumulative cap enforcement rejects the oversized second entry cleanly.
        let err = extract_migrate_zip_entries(&zip_bytes, 64).expect_err("must reject zip bomb");
        assert_eq!(err, "Decompressed zip exceeds max allowed size");

        // Verify exact-cap total is still accepted.
        let exact_zip = build_test_zip(&[(&first_name, &first_payload, zip::CompressionMethod::Deflated)]);
        let entries = extract_migrate_zip_entries(&exact_zip, first_payload.len() as u64)
            .expect("exact cap must succeed");
        assert_eq!(entries, vec![("assets/first.bin".to_string(), first_payload)]);
    }

    #[test]
    fn extract_migrate_zip_rejects_corrupt_and_non_hex_archives() {
        assert_eq!(
            extract_migrate_zip_entries(b"not a zip", 1024).expect_err("must reject corrupt zip"),
            "Invalid or corrupted zip file"
        );

        let zip_bytes = build_test_zip(&[("notes.txt", b"hello", zip::CompressionMethod::Stored)]);
        assert_eq!(
            extract_migrate_zip_entries(&zip_bytes, 1024).expect_err("must reject empty hex set"),
            "No compatible hex files found in zip"
        );
    }
}
