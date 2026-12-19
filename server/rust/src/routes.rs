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
    ARCHIVE_PREFIX, INLAY_REFS_VERSION,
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
use crate::plugin_storage::PluginStorage;
use crate::risu_account;
use crate::risu_save::{
    decode_risu_save, encode_risu_save_legacy, md5_hex, sha256_hex,
};
use crate::state::{now_ms, AppState, SessionEntry, SESSION_LIFETIME_MS};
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
                        let ip: std::net::IpAddr = args[i].parse().map_err(|_| format!("invalid host: {}", args[i]))?;
                        if !ip.is_loopback() {
                            return Err(format!("host must be loopback, got {ip}"));
                        }
                        host = Some(ip);
                    }
                }
                "--bind" => {
                    i += 1;
                    if i < args.len() {
                        let addr: std::net::SocketAddr = args[i].parse().map_err(|_| format!("invalid bind: {}", args[i]))?;
                        if !addr.ip().is_loopback() {
                            return Err(format!("bind must be loopback, got {addr}"));
                        }
                        bind = Some(addr);
                    }
                }
                "--help" | "-h" => {
                    usage_text();
                    return Ok(None);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
            i += 1;
        }
        if let Some(addr) = bind { port = addr.port(); }
        Ok(Some(Config { port, host, bind, dist, save }))
    }

    pub fn bind_addr(&self) -> std::net::SocketAddr {
        self.bind.unwrap_or_else(|| {
            std::net::SocketAddr::new(self.host.unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)), self.port)
        })
    }
}

pub fn usage_text() {
    eprintln!("usage: pocketrisu-server [--dist DIR] [--port N] [--host IP] [--bind IP:PORT] [--save DIR]");
}
pub const DB_BLOB_KEY: &str = "database/database.bin";
pub const DB_BACKUP_PREFIX: &str = "database/dbbackup-";
const BOOT_REMINDER_KEY: &str = "config/boot-backup-reminder";
const BACKUP_PATH_CONFIG_KEY: &str = "config/server-backup-path";
const INLAY_PATH_CONFIG_KEY: &str = "config/inlay-dir-path";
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
const BULK_READ_MAX_BYTES: usize = 256 * 1024 * 1024;
const BULK_WRITE_RESERVED_PREFIXES: &[&str] = &[
    "inlay/", "inlay_info/", "inlay_thumb/", "config/", "plugin-storage-snapshot/", "plugin-storage-blob/",
];
const MIGRATE_RESERVED_PREFIXES: &[&str] = &["config/", "plugin-storage-snapshot/", "plugin-storage-blob/"];
const AUTO_SWEEP_GRACE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const ARCHIVE_BATCH_MAX: usize = 100;
const BACKUP_FILENAME_RE: &str = "^risu-backup-\\d+\\.bin$";
const COMPRESS_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp"];

fn hex_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new("^[0-9a-fA-F]+$").unwrap())
}

fn backup_filename_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(BACKUP_FILENAME_RE).unwrap())
}

fn is_backup_filename(name: &str) -> bool {
    backup_filename_re().is_match(name)
}

// ── Glue helpers ─────────────────────────────────────────────────────────────

async fn drain_body(body: Body) -> Vec<u8> {
    axum::body::to_bytes(body, 2 * 1024 * 1024 * 1024).await.map(|b| b.to_vec()).unwrap_or_default()
}

/// POST bodies without content-type (fetch defaults) still parse as JSON.
async fn lenient_json(raw: Body) -> Value {
    let bytes = drain_body(raw).await;
    if bytes.is_empty() { return json!({}); }
    serde_json::from_slice(&bytes).unwrap_or(json!({}))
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

fn import_gate(state: &AppState) -> Option<Response> {
    if state.import_in_progress.load(Ordering::Relaxed) {
        return Some(err_json(StatusCode::CONFLICT, "Another import is already in progress"));
    }
    None
}

pub(crate) fn db_cache_view(state: &AppState) -> Option<Value> {
    let cached = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.clone();
    if cached.is_some() {
        return cached;
    }
    // server.cjs reads dbCache lazily; a cold stats call must load from disk.
    let _ = load_db_cache_if_missing(state);
    state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.clone()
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
    let dbg_decoded: Vec<&String> = db_obj.as_object().map(|m| m.keys().collect()).unwrap_or_default();
    let db_obj = backups::init_chat_store_from_disk(state, &db_obj);
    let dbg_inited: Vec<&String> = db_obj.as_object().map(|m| m.keys().collect()).unwrap_or_default();
    let view0 = strip_for_client(state, &db_obj, true);
    let dbg_stripped: Vec<&String> = view0.as_object().map(|m| m.keys().collect()).unwrap_or_default();
    let _ = std::fs::write("/tmp/keys.log", format!("{dbg_decoded:?} | {dbg_inited:?} | {dbg_stripped:?}\n"));
    let view = normalize_json(&view0);
    let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.set_db(view);
    cache.loaded = true;
    cache.hash = calculate_hash(&cache.db.clone().unwrap());
    Ok(true)
}

fn schedule_db_persist(state: Arc<AppState>, source: &'static str) {
    {
        let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.persist_queued = true;
    }
    let state2 = state.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(5000)).await;
        let _ = persist_db_cache(&state2);
        state2.db_cache.lock().unwrap_or_else(|e| e.into_inner()).persist_queued = false;
    });
    state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).persisting = Some(handle);
    let _ = source;
}

fn persist_db_cache(state: &AppState) -> Result<Option<String>, String> {
    // The CACHED view only — db_cache_view() would cold-load, and the cold
    // load flushes, which is how a flush used to recurse into itself.
    let cached = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.clone();
    // writePendingDb, cold branch: no stripped cache but the store has bodies.
    // Merge them onto what disk holds and write through without caching.
    if cached.is_none() {
        ensure_chat_store(state);
        if state.chat_store.is_empty() {
            return Ok(None);
        }
        let raw = state.db.kv_get(DB_BLOB_KEY).ok_or("Database blob missing")?;
        let (db_obj, _) = decode_database_with_persistent_chat_ids(state, &raw).map_err(|e| e.to_string())?;
        let stripped = normalize_json(&strip_for_client(state, &db_obj, true));
        let full = hydrate_for_disk(state, &stripped);
        let encoded = encode_risu_save_legacy(&full);
        // writePendingDb: a failed write of database.bin throws — the timer
        // was the only record that memory is ahead of disk.
        state.db.kv_set(DB_BLOB_KEY, &encoded).map_err(|e| e.to_string())?;
        let _ = state.db.create_backup_and_rotate(false);
        return Ok(Some(String::new()));
    }
    let view = cached.clone().ok_or("Database cache empty")?;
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
    state.db.kv_set(DB_BLOB_KEY, &encoded).map_err(|e| e.to_string())?;
    // server.cjs persistDbCacheWithChats: rebuild the store from what just
    // landed on disk so characters that left the db (archived, removed) drop out.
    state.chat_store.init_from_disk(&mut full.clone());
    let client_view = normalize_json(&strip_for_client(state, &full, true));
    let etag = compute_db_etag(state, &client_view);
    {
        let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.set_db(client_view);
        cache.etag = etag.clone();
    }
    *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
    let _ = state.db.create_backup_and_rotate(false);
    Ok(Some(etag))
}

/// server.cjs flushPendingDb: wait for the timer's write, then write whatever
/// the store holds ahead of disk. A cold cache with a live store still flushes
/// — that is exactly the "body saved while the cache was cold" case.
pub fn flush_pending_db_pub(state: &AppState) -> Result<(), String> {
    flush_pending_db(state)
}

fn flush_pending_db(state: &AppState) -> Result<(), String> {
    let (queued, cold_store) = {
        let cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        (cache.persist_queued, cache.db.is_none() && !state.chat_store.is_empty())
    };
    if !queued && !cold_store {
        return Ok(());
    }
    // Re-entrancy guard: the cold load flushes, and the flush decodes.
    let flushing = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).flushing.clone();
    if flushing.swap(true, Ordering::Relaxed) {
        return Ok(());
    }
    let handle = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).persisting.take();
    if let Some(handle) = handle {
        handle.abort();
    }
    let result = persist_db_cache(state);
    let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
    // writePendingDb: a failed write keeps the timer — it is the only record
    // that memory is still ahead of disk.
    cache.persist_queued = result.is_err();
    cache.flushing.store(false, Ordering::Relaxed);
    result.map(|_| ())
}

fn session_cookie_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(token) = auth::parse_session_cookie(headers) else { return false };
    let now = now_ms();
    state.sessions.blocking_entries().into_iter().any(|s| s.token == token && s.expires_at > now)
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

#[derive(Debug, Clone, Copy)]
pub struct OptionalPeerAddr(pub Option<std::net::SocketAddr>);

impl<S> axum::extract::FromRequestParts<S> for OptionalPeerAddr
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        let addr = parts
            .extensions
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|ci| ci.0);
        std::future::ready(Ok(OptionalPeerAddr(addr)))
    }
}

fn is_strict_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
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
        if let Ok((validated, _)) = crate::path_guard::validate_backup_dir_path(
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
    for key in state.db.list_snapshot_keys() {
        count += 1;
        let footprint = state.db.snapshot_cost(&key).unwrap_or(0) as i64;
        let plugin = PluginStorage::snapshot_bytes(&state.db, &snapshot_plugin_id(&key)) as i64;
        bytes += footprint + plugin;
        logical += state.db.kv_size(&key).unwrap_or(0) as i64 + PluginStorage::snapshot_logical_bytes(&state.db, &snapshot_plugin_id(&key)) as i64;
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

fn sum_inlay_fs_bytes(state: &AppState) -> usize {
    let mut total = 0usize;
    let idir = state.inlay_dir();
    for entry in inlay::list_inlay_files(&idir) {
        if let Ok(st) = std::fs::metadata(&entry.file_path) {
            total += st.len() as usize;
        }
        if let Some(sidecar) = inlay::inlay_sidecar_path(&idir, &entry.id) {
            if let Ok(st) = std::fs::metadata(&sidecar) {
                total += st.len() as usize;
            }
        }
    }
    total
}

fn estimate_server_backup_size(state: &AppState) -> usize {
    let mut total = state.db.kv_size(DB_BLOB_KEY).unwrap_or(0);
    for (_, size) in PluginStorage::list(&state.db) {
        total += size;
    }
    for (_, size) in state.db.kv_list_with_sizes("assets/").unwrap_or_default() {
        total += size;
    }
    for (_, size) in state.db.kv_list_with_sizes("inlay_meta/").unwrap_or_default() {
        total += size;
    }
    if let Ok(entries) = crate::cold_storage::list_cold_storage_backup_entries(&state.db) {
        for entry in entries {
            total += entry.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        }
    }
    for key in state.db.kv_list(ARCHIVE_PREFIX).unwrap_or_default() {
        total += state.db.kv_size(&key).unwrap_or(0);
    }
    total += sum_inlay_fs_bytes(state);
    total
}

fn password_of(state: &AppState) -> String {
    state.client_password.lock().unwrap().clone().unwrap_or_default()
}

fn current_version() -> String {
    let path = std::env::var("POCKETRISU_APP_DIR").unwrap_or_else(|_| ".".into());
    let text = std::fs::read_to_string(format!("{path}/package.json")).unwrap_or_default();
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("version").and_then(|v| v.as_str()).map(str::to_string))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

fn update_check_url() -> String {
    std::env::var("RISU_UPDATE_URL").unwrap_or_else(|_| "https://risu-update-worker.nodridan.workers.dev/check".into())
}

fn update_check_disabled() -> bool {
    std::env::var("RISU_UPDATE_CHECK").map(|v| v == "false").unwrap_or(false)
}

fn tunnel_disabled() -> bool {
    std::env::var("RISU_TUNNEL_DISABLED").map(|v| v == "true").unwrap_or(false)
}

fn deployment_type() -> &'static str {
    let default = if cfg!(target_os = "android") { "termux" } else { "portable" };
    let v = std::env::var("POCKETRISU_DEPLOYMENT_TYPE").unwrap_or_else(|_| default.into());
    if v.is_empty() { default } else { v.leak() }
}

fn x_session_id_of(headers: &HeaderMap) -> Option<String> {
    httpx::header_str(headers, "x-session-id")
}

fn lan_urls(state: &AppState) -> Vec<String> {
    let port = { let p = state.port.load(std::sync::atomic::Ordering::Relaxed); if p > 0 { p } else { DEFAULT_PORT } };
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .filter(|i| !i.is_loopback())
        .map(|i| format!("http://{}:{port}", i.ip()))
        .collect()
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

fn serve_asset(dist_dir: &std::path::Path, relative: &str, immutable: bool) -> Response {
    // Exact-case walk: macOS/Windows FS are case-insensitive, but aliases like
    // /API/leak.txt must not resolve to dist/api/leak.txt.
    let mut dir = dist_dir.to_path_buf();
    let mut found = false;
    let segments: Vec<&str> = relative.split('/').collect();
    for (i, seg) in segments.iter().enumerate() {
        let Ok(rd) = std::fs::read_dir(&dir) else { return err_json(StatusCode::NOT_FOUND, "Not found") };
        let exact = rd.filter_map(|e| e.ok()).any(|e| e.file_name() == OsStr::new(seg));
        if !exact {
            return err_json(StatusCode::NOT_FOUND, "Not found");
        }
        dir = dir.join(seg);
        if i + 1 == segments.len() {
            found = dir.is_file();
        }
    }
    if !found {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    }
    let candidate = dir;
    let Ok(bytes) = std::fs::read(&candidate) else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let ext = relative.rsplit('.').next().unwrap_or("");
    let mime = static_mime_from_ext(ext, &bytes);
    let mut res = Response::new(Body::from(bytes));
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_str(mime).unwrap());
    let cache = if immutable { "public, max-age=31536000, immutable" } else { "public, max-age=0" };
    res.headers_mut().insert("cache-control", HeaderValue::from_str(cache).unwrap());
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
    let Ok(html) = std::fs::read_to_string(dist.join("index.html")) else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let mut res = Response::new(Body::from(inject_node_flags(&html)));
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    res
}

async fn static_handler(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let Some(dist) = state.dist_dir.clone() else {
        return err_json(StatusCode::NOT_FOUND, "Not found");
    };
    let raw = uri.path();
    let path = raw.strip_prefix('/').unwrap_or(raw);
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
    let immutable = path.starts_with("assets/");
    serve_asset(&dist, path, immutable)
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
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let with_limit = |mut res: Response| {
        res.headers_mut()
            .insert("ratelimit-limit", HeaderValue::from_static("30"));
        res
    };
    let peer_ip = peer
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
    let has_forwarded_header = |name: &str| {
        headers
            .get_all(name)
            .iter()
            .any(|v| v.to_str().map(|s| !s.trim().is_empty()).unwrap_or(true))
    };
    let peer_loopback = peer.is_some_and(|addr| is_strict_loopback_ip(addr.ip()));
    if !peer_loopback || has_forwarded_header("x-forwarded-for") || has_forwarded_header("x-real-ip") {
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
    let body = lenient_json(body).await;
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
        .status()
        .await;
    match output {
        Ok(status) if status.success() => with_limit(Json(json!({ "ok": true })).into_response()),
        _ => with_limit(err_json(StatusCode::INTERNAL_SERVER_ERROR, "notification failed")),
    }
}

async fn test_auth(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let mut res = Response::new(Body::from(""));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    let password = password_of(&state);
    let body = if password.is_empty() {
        json!({ "status": "unset" })
    } else if auth::check_auth(&state, &headers, true).is_ok() || session_cookie_ok(&state, &headers) {
        json!({ "status": "success", "token": auth::create_server_jwt(&state.jwt_secret.lock().unwrap()) })
    } else {
        json!({ "status": "incorrect" })
    };
    let mut out = Json(body).into_response();
    *out.headers_mut() = res.headers().clone();
    out
}

async fn login(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Some((_, limit)) = auth::rate_limit(&state, "login", &headers, 10, 30_000) {
        let mut res = err_json_with(StatusCode::TOO_MANY_REQUESTS, "Too many attempts. Please wait and try again later.", json!({ "ratelimitLimit": limit }));
        let _ = &mut res;
        return res;
    }
    let mut res = Json(Value::Null).into_response();
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    let password = password_of(&state);
    if password.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Password not set");
    }
    let Some(input) = body.get("password").and_then(|v| v.as_str()) else {
        return err_json(StatusCode::BAD_REQUEST, "Password must be a string");
    };
    if auth::timing_safe_string_equal(input.trim(), password.trim()) {
        Json(json!({ "status": "success", "token": auth::create_server_jwt(&state.jwt_secret.lock().unwrap()) })).into_response()
    } else {
        err_json(StatusCode::BAD_REQUEST, "Password incorrect")
    }
}

async fn token_refresh(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let mut res = Json(Value::Null).into_response();
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    if let Some((_, _)) = auth::rate_limit(&state, "refresh", &headers, 30, 30_000) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": "Too many refresh attempts. Please try again later." }))).into_response();
    }
    let session_ok = session_cookie_ok(&state, &headers);
    let opts = CheckActiveSessionOpts {
        allow_expired: true,
        max_expired_age_ms: Some(if session_ok { 7 * 24 * 60 * 60 * 1000 } else { 15 * 60 * 1000 }), changes_data: true, allow_during_import: false, replaces_data: false, };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    Json(json!({ "token": auth::create_server_jwt(&state.jwt_secret.lock().unwrap()) })).into_response()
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
    let idle = tokio::task::spawn_blocking(move || lock.when_idle(std::time::Duration::from_secs(5)))
        .await
        .unwrap_or(false);
    if !idle {
        state.session_lock.unclaim(&id);
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Earlier writes are still in progress");
    }
    Json(json!({ "ok": true })).into_response()
}

async fn session_post(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if let Some(client_session_id) = x_session_id_of(&headers) {
        // The page reads its data right after booting, so it registers once
        // accepted writes under way have landed (session-lock.cjs).
        let id = client_session_id.clone();
        let lock = state.session_lock.clone();
        let idle = tokio::task::spawn_blocking(move || {
            crate::session_lock::when_session_writes_idle(&lock, || lock.register(&id, false))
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
    let token = existing.unwrap_or_else(|| uuid::Uuid::new_v4().to_string().replace('-', ""));
    let mut sessions = state.sessions.blocking_entries();
    sessions.retain(|s| s.expires_at > now);
    sessions.retain(|s| s.token != token);
    while sessions.len() >= 256 {
        sessions.remove(0);
    }
    sessions.push(SessionEntry { token: token.clone(), expires_at });
    state.sessions.replace_all(sessions).await;
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap().trim() == "https")
        .unwrap_or(false);
    let mut res = Json(json!({ "ok": true })).into_response();
    auth::set_session_cookie(res.headers_mut(), &token, expires_at, secure);
    res
}

async fn set_password(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Some((_, limit)) = auth::rate_limit(&state, "login", &headers, 10, 30_000) {
        return err_json_with(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Please wait and try again later.",
            json!({ "ratelimitLimit": limit }),
        );
    }
    let password = password_of(&state);
    if password.is_empty() {
        let raw = body.get("password").and_then(|v| v.as_str()).unwrap_or("");
        if raw.trim().is_empty() {
            return err_json(StatusCode::BAD_REQUEST, "Invalid password");
        }
        let path = state.save_dir.join("__password");
        if std::fs::write(&path, raw).is_ok() {
            *state.client_password.lock().unwrap() = Some(raw.to_string());
            return Json(json!({ "status": "success" })).into_response();
        }
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
    }
    err_json(StatusCode::BAD_REQUEST, "already set")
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
        .client
        .post(token_uri)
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
    let mut res = Response::new(Body::from(""));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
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
    if !httpx::is_hex(&hex_key) {
        let mut res = Response::new(Body::from(""));
        *res.status_mut() = StatusCode::BAD_REQUEST;
        res.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        return res;
    }
    let Some(key) = httpx::hex_to_string(&hex_key) else { return none_store() };
    if !ALLOWED_ASSET_KEY_PREFIXES.iter().any(|prefix| key.starts_with(prefix)) {
        return err_json_with(StatusCode::FORBIDDEN, "Forbidden asset key", json!({}));
    }
    let if_none = headers.get("if-none-match").and_then(|v| v.to_str().ok()).map(str::to_string);
    if key.starts_with("inlay/") {
        let id = key.strip_prefix("inlay/").unwrap();
        let idir = state.inlay_dir();
        let Some(file) = inlay::read_inlay_file(&idir, id) else { return none_store() };
        let etag = file.mtime_ms.to_string();
        if if_none.as_deref() == Some(etag.as_str()) {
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
    if key.starts_with("inlay_thumb/") {
        let id = key.strip_prefix("inlay_thumb/").unwrap();
        let idir = state.inlay_dir();
        let Some(sidecar) = inlay::read_inlay_sidecar(&idir, id) else { return none_store() };
        if sidecar.r#type != "image" || !matches!(sidecar.ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
            return none_store();
        }
        let Some(path) = inlay::resolve_inlay_file_path(&idir, id) else { return none_store() };
        let stat = std::fs::metadata(&path).ok();
        let etag = format!("thumb-{}", stat_mtime_ms(&path).unwrap_or(0.0) as u64);
        if if_none.as_deref() == Some(format!("\"{etag}\"").as_str()) {
            return cached_headers(&etag);
        }
        let _ = stat;
        if let Some((thumb, _)) = inlay::ensure_inlay_thumb(&idir, id, 320) {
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
    let Some(updated_at) = state.db.kv_get_updated_at(&key) else { return none_store() };
    let etag = updated_at.to_string();
    if if_none.as_deref() == Some(format!("\"{etag}\"").as_str()) {
        return cached_headers(&etag);
    }
    let Some(data) = state.db.kv_get(&key) else { return none_store() };
    let (binary, content_type) = resolve_asset_payload(&state, &key, &data);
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
// ── KV read / write / patch / flush / remove / list ──────────────────────────

async fn read_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(_fail) = auth::check_auth(&state, &headers, false) {
        return err_json(StatusCode::NOT_FOUND, "Not found");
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
    if key == DB_BLOB_KEY {
        // server.cjs read route flushes pending persists before decoding.
        if let Err(fail) = flush_pending_db(&state) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
        }
        if let Err(fail) = load_db_cache_if_missing(&state) {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
        }
        if state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.is_none() {
            return Response::new(Body::from(""));
        }
        let view = db_cache_view(&state).unwrap();
        {
            let keys: Vec<&String> = view.as_object().map(|m| m.keys().collect()).unwrap_or_default();
            let _ = std::fs::write("/tmp/readview.log", format!("{keys:?}\n"));
        }
        let value = encode_risu_save_legacy(&view);
        let etag = md5_hex(&value);
        if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let mut res = Response::new(Body::from(value));
        if let Ok(v) = HeaderValue::from_str(&etag) {
            res.headers_mut().insert("x-db-etag", v);
        }
        res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
        return res;
    }
    let idir = state.inlay_dir();
    let value = if key.starts_with("inlay/") {
        inlay::read_inlay_asset_payload(&state.db, &idir, key.strip_prefix("inlay/").unwrap())
    } else if key.starts_with("inlay_info/") {
        inlay::read_inlay_info_payload(&state.db, &idir, key.strip_prefix("inlay_info/").unwrap())
    } else {
        state.db.kv_get(&key)
    };
    let Some(value) = value else { return Response::new(Body::from("")) };
    let mut res = Response::new(Body::from(value));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
    res
}

async fn write_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(_fail) = auth::check_auth(&state, &headers, false) {
        return err_json(StatusCode::NOT_FOUND, "Not found");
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
    let content = drain_body(body).await;
    if content.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "File path required");
    }
    if !httpx::is_hex(&file_path) {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    }
    let Some(key) = httpx::hex_to_string(&file_path) else {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    };
    if key.starts_with("inlay/") {
        let id = key.strip_prefix("inlay/").unwrap().to_string();
        let parsed: Value = serde_json::from_slice(&content).unwrap_or(json!({}));
        let info_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("image").to_string();
        let ext = inlay::normalize_inlay_ext(parsed.get("ext").and_then(|v| v.as_str()).unwrap_or("bin"));
        let buffer = if info_type == "signature" {
            parsed.get("data").and_then(|v| v.as_str()).unwrap_or("").as_bytes().to_vec()
        } else {
            inlay::decode_data_uri(parsed.get("data").and_then(|v| v.as_str()).unwrap_or("")).map(|(b, _)| b).unwrap_or_default()
        };
        let info = json!({
            "ext": ext,
            "name": parsed.get("name").and_then(|v| v.as_str()).unwrap_or(&id),
            "type": info_type,
            "height": parsed.get("height"),
            "width": parsed.get("width"),
        });
        let idir = state.inlay_dir();
        let _ = inlay::write_inlay_file(&idir, &id, &ext, &buffer, Some(&info));
        let _ = state.db.kv_del(&key);
        let _ = state.db.kv_del(&format!("inlay_thumb/{id}"));
        let _ = state.db.kv_del(&format!("inlay_info/{id}"));
        return Json(json!({ "success": true })).into_response();
    }
    if key.starts_with("inlay_info/") {
        let id = key.strip_prefix("inlay_info/").unwrap().to_string();
        let parsed: Value = serde_json::from_slice(&content).unwrap_or(json!({}));
        let idir = state.inlay_dir();
        let _ = inlay::write_inlay_sidecar(&idir, &id, &parsed);
        let _ = state.db.kv_del(&key);
        return Json(json!({ "success": true })).into_response();
    }
    if key == DB_BLOB_KEY {
        let if_match = headers.get("x-if-match").and_then(|v| v.to_str().ok());
        let current_etag = state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if if_match.is_some() && current_etag.is_none() {
            let _ = load_db_cache_if_missing(&state);
            let etag = db_cache_view(&state).map(|view| compute_db_etag(&state, &view));
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = etag.clone();
        }
        let current_etag = state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone().or_else(|| db_cache_view(&state).map(|view| compute_db_etag(&state, &view)));
        if let (Some(if_match), Some(current)) = (if_match, &current_etag) {
            if if_match != current {
                return err_json_with(StatusCode::CONFLICT, "ETag mismatch - concurrent modification detected", json!({ "currentEtag": current }));
            }
        }
        let Ok(incoming) = decode_risu_save(&content) else {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Database merge failed" }))).into_response();
        };
        let incoming = normalize_json(&incoming);
        if !load_db_cache_if_missing(&state).unwrap_or(false) {
            // server.cjs: cold cache with no blob starts from an empty db.
            let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.set_db(json!({}));
            cache.loaded = true;
        }
        let current = db_cache_view(&state).unwrap();
        if let Some(conflict) = find_archive_conflicts(Some(&current), &incoming, None) {
            return err_json_with(StatusCode::CONFLICT, &format!("Write rejected: {conflict}"), json!({ "code": "ARCHIVE_GUARD_REJECTED", "currentEtag": current_etag }));
        }
        let losses = manifests::find_asset_manifest_loss_owners(&current, &incoming);
        if !losses.is_empty() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Write aborted: asset manifest integrity check failed" }))).into_response();
        }
        let mut full_db = hydrate_for_disk(&state, &incoming);
        let restore = restore_unmerged_archived_chats(&state, &full_db);
        full_db = restore.db;
        if !crate::archive::find_stub_flag_loss_chats(&full_db).is_empty() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Write aborted: chat data integrity check failed" }))).into_response();
        }
        if let Ok(report) = PluginStorage::migrate_from_db(&state.db, &full_db, true) {
            if report.migrated {
                full_db.as_object_mut().unwrap().insert("pluginCustomStorage".into(), json!({}));
            }
        }
        let merged = encode_risu_save_legacy(&full_db);
        let mut mutable = full_db.clone();
        state.chat_store.init_from_disk(&mut mutable);
        if state.db.kv_set(DB_BLOB_KEY, &merged).is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "Database merge failed" }))).into_response();
        }
        let persisted_view = normalize_json(&strip_for_client(&state, &full_db, true));
        let persisted_etag = compute_db_etag(&state, &persisted_view);
        *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(persisted_etag.clone());
        state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).set_db(persisted_view.clone());
        let _ = state.db.create_backup_and_rotate(false);
        let diagnostics = database_hash_diagnostics(&persisted_view);
        return Json(json!({
            "success": true,
            "etag": persisted_etag,
            "keyHashes": diagnostics.0,
            "characterHashes": diagnostics.1,
            "duplicateCharIds": diagnostics.2,
            "serverHash": format!("{:x}", calculate_hash(&persisted_view)),
        })).into_response();
    }
    let _ = state.db.kv_set(&key, &content);
    Json(json!({ "success": true })).into_response()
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

fn apply_plugin_kv_ops(state: &AppState, kv_ops: &[Value]) {
    for kv_op in kv_ops {
        let key = kv_op.get("key").and_then(|v| v.as_str()).unwrap_or("");
        if kv_op.get("op").and_then(|v| v.as_str()) == Some("remove") {
            let _ = PluginStorage::remove(&state.db, key);
        } else {
            let _ = PluginStorage::set(&state.db, key, kv_op.get("value").unwrap_or(&Value::Null));
        }
    }
}

async fn patch_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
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
    let content = drain_body(body).await;
    let body_json: Value = serde_json::from_slice(&content).unwrap_or(Value::Null);
    let Some(file_path) = httpx::normalize_file_path_header(headers.get("file-path").and_then(|v| v.to_str().ok())) else {
        return err_json(StatusCode::BAD_REQUEST, "File path, patch, and expected hash required");
    };
    let patch = body_json.get("patch").cloned().filter(|p| !p.is_null());
    let expected_hash = body_json.get("expectedHash").and_then(|v| v.as_str()).unwrap_or("");
    let Some(patch) = patch else {
        return err_json(StatusCode::BAD_REQUEST, "File path, patch, and expected hash required");
    };
    if !httpx::is_hex(&file_path) {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    }
    let Some(decoded_key) = httpx::hex_to_string(&file_path) else {
        return err_json(StatusCode::BAD_REQUEST, "Invaild Path");
    };
    let is_db = decoded_key == DB_BLOB_KEY;
    if is_db {
        let loaded = match load_db_cache_if_missing(&state) {
            Ok(loaded) => loaded,
            Err(fail) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail),
        };
        if !loaded {
            state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).set_db(json!({}));
        }
    }
    let current = db_cache_view(&state).unwrap_or(json!({}));
    let partition = partition_plugin_storage_ops(&patch);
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
    let rest = Value::Array(partition.rest.clone());
    let server_hash = {
        let gen = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).gen;
        let mut cache = state.patch_cache.lock().await;
        if is_db {
            format!("{:x}", cache.hash(&current, gen))
        } else {
            format!("{:x}", calculate_hash(&current))
        }
    };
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
        apply_plugin_kv_ops(&state, &partition.kv_ops);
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
        return Json(json!({ "success": true, "appliedOperations": partition.kv_ops.len(), "etag": etag })).into_response();
    }
    let snapshot = if is_db { clone_patch_snapshot(&current, &rest) } else { current.clone() };
    let (applied, applied_count) = match apply_patch(snapshot, &rest) {
        Ok(result) => result,
        Err(err) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Patch application failed: {}", err.message)),
    };
    if !applied.is_object() {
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
        if let Some(conflict) = find_archive_conflicts(Some(&current), &next, Some(&rest)) {
            let etag = compute_db_etag(&state, &current);
            *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
            return err_json_with(StatusCode::CONFLICT, &format!("Patch rejected: {conflict}"), json!({ "code": "ARCHIVE_GUARD_REJECTED", "currentEtag": etag }));
        }
    }
    if is_db {
        let gen = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).gen;
        state.patch_cache.lock().await.update(&current, &next, &rest, gen);
    }
    state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).set_db(next.clone());
    if is_db {
        let gen = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).gen;
        state.patch_cache.lock().await.adopt_gen(gen);
    }
    if is_db {
        state.chat_store.forget_listed_chat_posts(&next);
        // The kv writes land only after the DB patch succeeded.
        apply_plugin_kv_ops(&state, &partition.kv_ops);
        schedule_db_persist(state.clone(), "patch");
    } else {
        let encoded = msgpack::encode(&next);
        let _ = state.db.kv_set(&decoded_key, &encoded);
    }
    let etag = if is_db {
        let etag = compute_db_etag(&state, &next);
        *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag.clone());
        json!(etag)
    } else {
        Value::Null
    };
    Json(json!({ "success": true, "appliedOperations": applied_count, "etag": etag })).into_response()
}

async fn db_flush_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !session_cookie_ok(&state, &headers) && auth::check_auth(&state, &headers, false).is_err() {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    if let Err(fail) = flush_pending_db(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    Json(json!({ "success": true, "etag": state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone() })).into_response()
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
    if key.starts_with("assets/") || key.starts_with("remotes/") {
        return err_json(StatusCode::CONFLICT, "asset removal must go through server-side cleanup");
    }
    if key == DB_BLOB_KEY {
        invalidate_db_cache(&state);
    }
    if key.starts_with("inlay/") {
        let id = key.strip_prefix("inlay/").unwrap();
        let idir = state.inlay_dir();
        inlay::delete_inlay_file(&idir, id);
        let _ = state.db.kv_del(&key);
        let _ = state.db.kv_del(&format!("inlay_thumb/{id}"));
        let _ = state.db.kv_del(&format!("inlay_info/{id}"));
        return Json(json!({ "success": true })).into_response();
    }
    if key.starts_with("inlay_info/") {
        let idir = state.inlay_dir();
        if let Some(sidecar) = inlay::inlay_sidecar_path(&idir, key.strip_prefix("inlay_info/").unwrap()) {
            let _ = std::fs::remove_file(sidecar);
        }
    }
    if is_snapshot_key(&key) {
        let _ = PluginStorage::drop_snapshot(&state.db, &snapshot_plugin_id(&key));
        let _ = state.db.kv_del(&key);
        return Json(json!({ "success": true })).into_response();
    }
    let _ = state.db.kv_del(&key);
    Json(json!({ "success": true })).into_response()
}

async fn list_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let key_prefix = headers.get("key-prefix").and_then(|v| v.to_str().ok()).unwrap_or("");
    let data = if key_prefix == "inlay/" {
        let idir = state.inlay_dir();
        let mut keys: Vec<String> = inlay::list_inlay_files(&idir).into_iter().map(|entry| format!("inlay/{}", entry.id)).collect();
        for key in state.db.kv_list("inlay/").unwrap_or_default() {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    } else {
        state.db.kv_list(key_prefix).unwrap_or_default()
    };
    Json(json!({ "success": true, "content": data })).into_response()
}

// ── Server logs ──────────────────────────────────────────────────────────────

async fn logs_post_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let content = drain_body(body).await;
    let parsed: Value = serde_json::from_slice(&content).unwrap_or(Value::Null);
    let entries: Vec<Value> = if let Some(array) = parsed.as_array() { array.clone() } else { vec![parsed] };
    if entries.is_empty() {
        return Json(json!({ "success": true, "written": 0 })).into_response();
    }
    if entries.len() > 1000 {
        return err_json(StatusCode::PAYLOAD_TOO_LARGE, "too many entries (max 1000)");
    }
    let written = state.log_store.add_log_batch(&entries).unwrap_or(0);
    Json(json!({ "success": true, "written": written })).into_response()
}

async fn logs_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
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
        since: q.get("since").and_then(|v| v.as_f64()).map(|v| v as u64),
        exclude_levels: csv("exclude_levels"),
        exclude_origins: csv("exclude_origins"),
        exclude_background: q.get("exclude_background").and_then(|v| v.as_str()) == Some("1"),
        before_id: q.get("before_id").and_then(|v| v.as_f64()).map(|v| v as i64),
        limit: q.get("limit").and_then(|v| v.as_f64()).map(|v| v as i64),
    };
    let content = logs::query_logs(&state.log_store, &filter);
    let total = logs::count_logs(&state.log_store, &filter);
    Json(json!({ "success": true, "content": content, "total": total })).into_response()
}

async fn logs_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let _ = state.log_store.clear();
    Json(json!({ "success": true })).into_response()
}

// ── Request logs ─────────────────────────────────────────────────────────────

async fn request_logs_post_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let content = drain_body(body).await;
    let parsed: Value = serde_json::from_slice(&content).unwrap_or(Value::Null);
    let entries: Vec<Value> = if let Some(array) = parsed.as_array() { array.clone() } else { vec![parsed] };
    let written = state.request_log_store.add_batch(&entries).unwrap_or(0);
    Json(json!({ "success": true, "written": written })).into_response()
}

async fn request_logs_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let q = httpx::query_json(&query);
    let with_bodies = q.get("bodies").and_then(|v| v.as_str()) == Some("1");
    let content = state.request_log_store.query(&q, with_bodies);
    let total = state.request_log_store.count(&q);
    Json(json!({ "success": true, "content": content, "total": total })).into_response()
}

async fn request_logs_usage_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let q = httpx::query_json(&query);
    let mut usage = state.request_log_store.usage(&q);
    if let Some(map) = usage.as_object_mut() {
        map.insert("dimensions".into(), crate::request_logs::usage_dimensions());
    }
    Json(usage).into_response()
}

async fn request_logs_stats_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let mut out = state.request_log_store.storage_stats();
    if let Some(map) = out.as_object_mut() {
        map.insert("success".into(), json!(true));
    }
    Json(out).into_response()
}

async fn request_logs_get_one_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    match state.request_log_store.get(id) {
        Some(entry) => Json(json!({ "success": true, "content": entry })).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response(),
    }
}

async fn request_logs_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let _ = state.request_log_store.clear();
    if httpx::query_json(&query).get("usage").and_then(|v| v.as_str()) == Some("1") {
        let _ = state.request_log_store.clear_usage();
    }
    Json(json!({ "success": true })).into_response()
}

// ── Plugin storage ───────────────────────────────────────────────────────────

async fn plugin_storage_index_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let entries: Vec<Value> = PluginStorage::list(&state.db)
        .into_iter()
        .map(|(key, size)| json!({ "key": key, "size": size }))
        .collect();
    Json(json!({ "entries": entries, "migrated": PluginStorage::is_migrated(&state.db) })).into_response()
}

async fn plugin_storage_all_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let body: String = PluginStorage::entries_raw(&state.db)
        .into_iter()
        .map(|(key, text)| format!("{}\n", serde_json::to_string(&[Value::String(key), Value::String(text)]).unwrap()))
        .collect();
    let mut res = Response::new(Body::from(body));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson; charset=utf-8"));
    res
}

// ── Asset manifests ──────────────────────────────────────────────────────────

async fn manifests_stats_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let mut out = state.manifests.stats();
    if let Some(map) = out.as_object_mut() {
        map.insert("success".into(), json!(true));
    }
    Json(out).into_response()
}

async fn manifests_owner_get_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path((kind, owner_id)): Path<(String, String)>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let Some(descriptor) = state.manifests.get_live_descriptor(&kind, &owner_id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Asset manifest owner not found" }))).into_response();
    };
    let mut value = descriptor_to_value(&descriptor);
    if let Some(map) = value.as_object_mut() {
        map.insert("ownerKind".into(), json!(kind));
        map.insert("ownerId".into(), json!(owner_id));
    }
    Json(value).into_response()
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
    let q = httpx::query_json(&query);
    let offset = q.get("offset").and_then(|v| v.as_i64()).unwrap_or(0);
    let limit = q.get("limit").and_then(|v| v.as_i64()).unwrap_or(200);
    let search = q.get("search").and_then(|v| v.as_str()).unwrap_or("");
    match state.manifests.get_page(&manifest_id, offset, limit, search) {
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
    let max_distance = body.get("maxDistance").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
    let (resolved, fuzzy) = state.manifests.resolve_names(&owners, &names, max_distance);
    Json(json!({ "resolved": resolved, "fuzzy": fuzzy })).into_response()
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
    // ensureDatabaseCache(): the canonical cache loads (and flushes what the
    // store holds ahead of it) before the owner is looked up.
    if let Err(fail) = load_db_cache_if_missing(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    let current = db_cache_view(&state).unwrap_or(json!({}));
    // locateAssetManifestOwner(): the owner must exist in the client view
    // before the SQLite live pointer advances.
    let Some((collection_key, index, descriptor_key, nested)) = locate_asset_manifest_owner(&current, &kind, &owner_id) else {
        return err_json(
            StatusCode::BAD_REQUEST,
            &format!("Asset manifest owner not found: {kind}/{owner_id}"),
        );
    };
    let expected = body.get("expectedManifestId").and_then(|v| v.as_str());
    let operations = body.get("operations").cloned().unwrap_or(Value::Null);
    let descriptor = match state.manifests.apply_operations(&kind, &owner_id, expected, &operations) {
        Ok(descriptor) => descriptor,
        Err(err) => {
            let message = err.to_string();
            if message.starts_with("Asset manifest revision conflict") {
                let live = state.manifests.get_live_descriptor(&kind, &owner_id);
                let current_json = live.as_ref().map(descriptor_to_value).map(|mut v| {
                    if let Some(map) = v.as_object_mut() {
                        map.insert("ownerKind".into(), json!(kind));
                        map.insert("ownerId".into(), json!(owner_id));
                    }
                    v
                });
                return err_json_with(
                    StatusCode::CONFLICT,
                    &message,
                    json!({ "current": current_json.unwrap_or(Value::Null) }),
                );
            }
            return err_json(StatusCode::BAD_REQUEST, &message);
        }
    };
    let enriched = {
        let mut value = descriptor_to_value(&descriptor);
        if let Some(map) = value.as_object_mut() {
            map.insert("ownerKind".into(), json!(kind));
            map.insert("ownerId".into(), json!(owner_id));
        }
        value
    };
    // replaceCachedAssetManifestDescriptor(): the client view carries the new
    // descriptor, so a stale patch and a stale full write both conflict.
    let Some(next) = replace_cached_asset_manifest_descriptor(&current, &collection_key, index, &descriptor_key, nested, &enriched) else {
        return err_json(
            StatusCode::BAD_REQUEST,
            &format!("Asset manifest owner not found in database cache: {kind}/{owner_id}"),
        );
    };
    let patch = json!([{ "op": "replace", "path": format!("/{collection_key}"), "value": next[&collection_key].clone() }]);
    let gen = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).gen;
    state.patch_cache.lock().await.update(&current, &next, &patch, gen);
    state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).set_db(next.clone());
    let etag = compute_db_etag(&state, &next);
    *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag);
    schedule_db_persist(state.clone(), "asset-manifest");
    Json(enriched).into_response()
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
    let content = drain_body(body).await;
    let keys: Value = serde_json::from_slice(&content).unwrap_or(Value::Array(Vec::new()));
    let keys: Vec<String> = keys.as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    let accepts_binary = headers.get("accept").and_then(|v| v.to_str().ok()).unwrap_or("").contains("application/octet-stream");
    let idir = state.inlay_dir();
    let resolve = |key: &str| -> Option<Vec<u8>> {
        let mut value = if key.starts_with("inlay_info/") {
            inlay::read_inlay_info_payload(&state.db, &idir, key.strip_prefix("inlay_info/").unwrap())
        } else {
            None
        };
        if value.is_none() {
            value = state.db.kv_get(key);
        }
        value
    };
    if accepts_binary {
        let mut total = 4usize;
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for key in &keys {
            let Some(value) = resolve(key) else { continue };
            total += 4 + key.len() + 4 + value.len();
            if total > BULK_READ_MAX_BYTES {
                return err_json(StatusCode::PAYLOAD_TOO_LARGE, "Bulk-read response exceeds maximum allowed size");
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
        return res;
    }
    let mut results: Vec<Value> = Vec::new();
    let mut total = 2usize;
    for key in &keys {
        let Some(value) = resolve(key) else { continue };
        total += key.len() + (value.len() * 4 / 3) + 32;
        if total > BULK_READ_MAX_BYTES {
            return err_json(StatusCode::PAYLOAD_TOO_LARGE, "Bulk-read response exceeds maximum allowed size");
        }
        use base64::Engine;
        results.push(json!({ "key": key, "value": base64::engine::general_purpose::STANDARD.encode(&value) }));
    }
    Json(results).into_response()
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
    let content = drain_body(body).await;
    let entries: Value = serde_json::from_slice(&content).unwrap_or(Value::Array(Vec::new()));
    let entries: Vec<Value> = entries.as_array().cloned().unwrap_or_default();
    for entry in &entries {
        let key = entry.get("key").and_then(|v| v.as_str()).unwrap_or("");
        if key.is_empty() || entry.get("value").and_then(|v| v.as_str()).is_none() {
            return err_json(StatusCode::BAD_REQUEST, "Each bulk-write entry requires string key and base64 value");
        }
        if key == DB_BLOB_KEY || BULK_WRITE_RESERVED_PREFIXES.iter().any(|prefix| key.starts_with(prefix)) {
            return err_json_with(StatusCode::BAD_REQUEST, &format!("Key cannot be written through bulk-write: {key}"), json!({}));
        }
    }
    use base64::Engine;
    for entry in &entries {
        let key = entry.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(entry.get("value").and_then(|v| v.as_str()).unwrap_or(""));
        if let Ok(bytes) = decoded {
            let _ = state.db.kv_set(key, &bytes);
        }
    }
    Json(json!({ "success": true, "count": entries.len() })).into_response()
}

// ── Storage dashboard ────────────────────────────────────────────────────────

fn compute_asset_sweep(state: &AppState, include_assets: bool, asset_grace_ms: u64, include_remotes: bool) -> Value {
    let db_obj;
    let mut asset_victims: Vec<(String, usize)> = Vec::new();
    let mut uncleanable: HashSet<String> = HashSet::new();
    let mut assets: Vec<(String, usize)> = Vec::new();
    if include_assets {
        if let Err(fail) = flush_pending_db(state) {
            return json!({ "error": fail });
        }
        let Some(raw) = state.db.kv_get(DB_BLOB_KEY) else { return json!({ "error": "No database blob" }) };
        let Ok(decoded) = decode_risu_save(&raw) else { return json!({ "error": "Database decode failed" }) };
        db_obj = decoded;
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
        if state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.is_none() {
            return json!({ "error": "No database blob" });
        }
        db_obj = db_cache_view(state).unwrap();
    }
    let mut remote_victims: Vec<(String, usize)> = Vec::new();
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
        let now = now_ms();
        for (key, size) in &remote_rows {
            if key.ends_with(".meta") {
                continue;
            }
            remotes_scanned += 1;
            let base = key.trim_start_matches("remotes/").to_string();
            if !base.ends_with(".local.bin") {
                continue;
            }
            let cha_id = base.trim_end_matches(".local.bin");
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
            if !key.ends_with(".meta") {
                continue;
            }
            let remote_key = key.trim_end_matches(".meta").to_string();
            if !remote_rows.iter().any(|(k, _)| *k == remote_key) {
                remote_victims.push((key.clone(), *size));
            }
        }
    }
    let victims: Vec<(String, usize)> = asset_victims.iter().chain(remote_victims.iter()).cloned().collect();
    let now = now_ms();
    for meta_key in &meta_creates {
        let _ = state.db.kv_set(meta_key, format!("{{\"lastUsed\":{now}}}").as_bytes());
    }
    for (key, _) in &victims {
        let _ = state.db.kv_del(key);
    }
    let deleted = victims.len();
    let bytes: usize = victims.iter().map(|(_, size)| *size).sum();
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

async fn db_stats_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let bdir0 = backups_dir(&state).await;
    let _ = &bdir0;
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
    let mut prefixes = serde_json::Map::new();
    let backup_keys = state.db.kv_list(DB_BACKUP_PREFIX).unwrap_or_default();
    let mut backup_total = 0i64;
    let mut backup_oldest: Option<i64> = None;
    let mut backup_newest: Option<i64> = None;
    for key in &backup_keys {
        let logical = if is_snapshot_key(key) {
            PluginStorage::snapshot_logical_bytes(&state.db, &snapshot_plugin_id(key)) as i64
        } else { 0 };
        let size = state.db.kv_size(key).unwrap_or(0) as i64 + logical;
        backup_total += size;
        if let Some(ts) = key.strip_prefix(DB_BACKUP_PREFIX).and_then(|s| s.strip_suffix(".bin")).and_then(|s| s.parse::<i64>().ok()) {
            let ts = ts * 100;
            backup_oldest = Some(backup_oldest.map(|o| o.min(ts)).unwrap_or(ts));
            backup_newest = Some(backup_newest.map(|n| n.max(ts)).unwrap_or(ts));
        }
    }
    prefixes.insert(DB_BACKUP_PREFIX.into(), json!({ "totalSize": backup_total, "count": backup_keys.len() }));
    for prefix in ["assets/", "remotes/", "inlay/", "inlay_thumb/", "inlay_meta/", "inlay_info/", "coldstorage/", "archive/", "archive-meta/"] {
        let items = state.db.kv_list_with_sizes(prefix).unwrap_or_default();
        // server.cjs reports logical (reassembled) sizes per kv key.
        let total: i64 = items.iter().map(|(key, _)| state.db.kv_size(key).unwrap_or(0) as i64).sum();
        prefixes.insert(prefix.into(), json!({ "totalSize": total, "count": items.len()}));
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
    let backup_disk = json!({ "free": bfree, "total": btotal, "path": bdir.to_string_lossy(), "sameAsSaveDir": same_filesystem(dir, &bdir) });
    let idir = state.inlay_dir();
    let (ifree, itotal) = disk_free_stat(&idir);
    let inlay_disk = json!({ "free": ifree, "total": itotal, "path": idir.to_string_lossy(), "sameAsSaveDir": same_filesystem(dir, &idir) });
    let mut file_backups = json!({ "count": 0, "totalSize": 0, "oldest": null, "newest": null });
    if let Ok(entries) = std::fs::read_dir(&bdir) {
        let mut count = 0;
        let mut size = 0i64;
        let mut oldest: Option<f64> = None;
        let mut newest: Option<f64> = None;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_backup_filename(&name) { continue; }
            let Ok(Some((canon_path, st))) = crate::path_guard::resolve_existing_regular_file_in_dir(&bdir, &name) else {
                continue;
            };
            let _ = &canon_path;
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
    let stripped = db_cache_view(&state);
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
                if stub.archived_at > 0 { trash_count += 1; }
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
                let mut size = 0;
                for (key, item) in state.db.kv_list_with_sizes("assets/").unwrap_or_default() {
                    let bn = stats_basename(&json!(key)).unwrap_or_default();
                    if !set.contains(&bn) { count += 1; size += item; }
                }
                Ok(json!({ "count": count, "totalSize": size, "available": true }))
            })();
            if let Ok(value) = scanned {
                orphan = value;
            }
        }
    }
    let inlay_fs_bytes = sum_inlay_fs_bytes(&state) as i64;
    Json(json!({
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
        "estimatedBackupSize": estimate_server_backup_size(&state) as i64,
        "inlayFsBytes": inlay_fs_bytes,
        "backups": {
            "kv": { "count": backup_keys.len(), "totalSize": backup_total, "oldest": backup_oldest, "newest": backup_newest },
            "file": file_backups,
        },
        "trashed": trashed,
        "orphan": orphan,
        "archiveOrphan": archive_orphan,
        "etag": state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    }))
    .into_response()
}


async fn db_stats_characters_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    ensure_chat_store(&state);
    let raw = state.db.kv_get(DB_BLOB_KEY);
    let Some(raw) = raw else {
        return Json(json!({ "characters": [], "orphan": { "count": 0, "totalSize": 0 }, "chatBytesNote": "estimate" })).into_response();
    };
    let Ok(db_obj) = decode_risu_save(&raw) else {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Database decode failed");
    };
    let mut asset_size: Vec<(String, i64)> = Vec::new();
    for (key, size) in state.db.kv_list_with_sizes("assets/").unwrap_or_default() {
        asset_size.push((stats_basename(&json!(key)).unwrap_or_default(), size as i64));
    }
    let mut remote_size: Vec<(String, i64)> = Vec::new();
    for (key, size) in state.db.kv_list_with_sizes("remotes/").unwrap_or_default() {
        let bn = stats_basename(&json!(key)).unwrap_or_default();
        let bn = bn.strip_suffix(".meta").unwrap_or(&bn).to_string();
        let cha_id = bn.strip_suffix(".local.bin").unwrap_or(&bn).to_string();
        if !cha_id.is_empty() {
            remote_size.push((cha_id, size as i64));
        }
    }
    let remote_get = |id: &str| remote_size.iter().filter(|(k, _)| k == id).map(|(_, v)| *v).sum::<i64>();
    let mut claimed: HashSet<String> = HashSet::new();
    let mut characters: Vec<Value> = Vec::new();
    let chars = db_obj.get("characters").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    for cha in &chars {
        let mut refs: Vec<String> = Vec::new();
        let mut collect = |v: Option<&Value>| { if let Some(v) = v { if let Some(bn) = stats_basename(v) { refs.push(bn); } } };
        collect(cha.get("image"));
        if let Some(list) = cha.get("emotionImages").and_then(|e| e.as_array()) {
            for em in list { collect(em.get(1)); }
        }
        if let Some(list) = cha.get("additionalAssets").and_then(|e| e.as_array()) {
            for em in list { collect(em.get(1)); }
        }
        if let Some(files) = cha.get("vits").and_then(|v| v.get("files")).and_then(|f| f.as_object()) {
            for value in files.values() { collect(Some(value)); }
        }
        if let Some(list) = cha.get("ccAssets").and_then(|a| a.as_array()) {
            for a in list { collect(a.get("uri")); }
        }
        let mut img_bytes = 0i64;
        for bn in &refs {
            if claimed.contains(bn) { continue; }
            if let Some((_, sz)) = asset_size.iter().find(|(k, _)| k == bn) {
                img_bytes += sz;
                claimed.insert(bn.clone());
            }
        }
        let remote_bytes = remote_get(cha.get("chaId").and_then(|v| v.as_str()).unwrap_or(""));
        let char_chats = state.chat_store.chats_of(cha.get("chaId").and_then(|v| v.as_str()).unwrap_or(""));
        let chat_bytes: i64 = char_chats.map(|m| m.values().map(|c| c.to_string().len() as i64).sum()).unwrap_or(0);
        let mut card = cha.as_object().cloned().unwrap_or_default();
        card.remove("chats");
        let card_bytes = serde_json::to_string(&Value::Object(card)).map(|t| t.len() as i64).unwrap_or(0);
        characters.push(json!({
            "chaId": cha.get("chaId").and_then(|v| v.as_str()).unwrap_or(""),
            "name": cha.get("name").and_then(|v| v.as_str()).unwrap_or(""),
            "image": cha.get("image").and_then(|v| v.as_str()).unwrap_or(""),
            "trashed": cha.get("trashTime").and_then(|v| v.as_i64()).unwrap_or(0) != 0,
            "cardBytes": card_bytes,
            "imgBytes": img_bytes + remote_bytes,
            "chatBytes": chat_bytes,
            "totalBytes": card_bytes + img_bytes + remote_bytes + chat_bytes,
        }));
    }
    for stub in archived_stubs_of(&db_obj) {
        let meta = read_archive_meta(&state.db, &stub.cha_id, stub.archived_at).ok().flatten();
        let refs: Vec<String> = match &meta {
            Some(meta) => meta.get("assetRefs").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_else(|| vec![stub.stub.get("image").and_then(|v| v.as_str()).unwrap_or("").to_string()]),
            None => vec![stub.stub.get("image").and_then(|v| v.as_str()).unwrap_or("").to_string()],
        };
        let mut img_bytes = remote_get(&stub.cha_id);
        for reference in &refs {
            let bn = stats_basename(&json!(reference)).unwrap_or_default();
            if bn.is_empty() || claimed.contains(&bn) { continue; }
            if let Some((_, sz)) = asset_size.iter().find(|(k, _)| k == &bn) {
                img_bytes += sz;
                claimed.insert(bn);
            }
        }
        let card_bytes = meta.as_ref().and_then(|m| m.get("cardBytes")).and_then(|v| v.as_i64()).unwrap_or(0);
        let chat_bytes = meta.as_ref().and_then(|m| m.get("chatBytes")).and_then(|v| v.as_i64()).unwrap_or(0);
        let archived_at = stub.archived_at;
        let payload = state.db.kv_size(&archive_key(&stub.cha_id, archived_at)).unwrap_or(0);
        characters.push(json!({
            "chaId": stub.cha_id,
            "name": stub.name,
            "image": stub.stub.get("image").and_then(|v| v.as_str()).unwrap_or(""),
            "trashed": false,
            "archived": true,
            "archiveMissing": meta.is_none() || payload == 0,
            "cardBytes": card_bytes,
            "imgBytes": img_bytes,
            "chatBytes": chat_bytes,
            "totalBytes": card_bytes + img_bytes + chat_bytes,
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
            let mut total = 0i64;
            for (key, size) in state.db.kv_list_with_sizes("assets/").unwrap_or_default() {
                let bn = stats_basename(&json!(key)).unwrap_or_default();
                if !set.contains(&bn) { count += 1; total += size as i64; }
            }
            orphan = json!({ "count": count, "totalSize": total, "available": true });
        }
    }
    characters.sort_by(|a, b| b.get("totalBytes").and_then(|v| v.as_i64()).unwrap_or(0).cmp(&a.get("totalBytes").and_then(|v| v.as_i64()).unwrap_or(0)).then_with(|| b.get("archived").is_some().cmp(&a.get("archived").is_some())));
    let etag = state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Json(json!({
        "characters": characters,
        "orphan": orphan,
        "chatBytesNote": "JSON.stringify estimate; on-disk msgpack ~0.6x",
        "etag": etag,
    }))
    .into_response()
}

async fn db_stats_modules_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let Some(raw) = state.db.kv_get(DB_BLOB_KEY) else {
        return Json(json!({ "modules": [] })).into_response();
    };
    let Ok(db_obj) = decode_risu_save(&raw) else {
        return Json(json!({ "modules": [] })).into_response();
    };
    let asset_size: HashMap<String, usize> = state
        .db
        .kv_list_with_sizes("assets/")
        .unwrap_or_default()
        .iter()
        .filter_map(|(key, size)| stats_basename(&json!(key)).map(|bn| (bn, *size)))
        .collect();
    let list = db_obj.get("modules").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    let mut modules: Vec<Value> = Vec::new();
    for m in &list {
        let id = m.get("id").or_else(|| m.get("namespace")).or_else(|| m.get("name")).and_then(|v| v.as_str()).unwrap_or("");
        let name = m.get("name").or_else(|| m.get("namespace")).and_then(|v| v.as_str()).unwrap_or("");
        let mut body = m.as_object().unwrap().clone();
        body.remove("assets");
        let body_bytes = serde_json::to_string(&Value::Object(body)).map(|s| s.len()).unwrap_or(0);
        let mut seen = HashSet::new();
        let mut asset_bytes = 0usize;
        for a in m.get("assets").and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
            let Some(bn) = a.get(1).and_then(|v| v.as_str()).and_then(|v| stats_basename(&json!(v))) else { continue };
            if !seen.insert(bn.clone()) {
                continue;
            }
            if let Some(size) = asset_size.get(&bn) {
                asset_bytes += *size;
            }
        }
        modules.push(json!({ "id": id, "name": name, "bodyBytes": body_bytes, "assetBytes": asset_bytes, "totalBytes": body_bytes + asset_bytes }));
    }
    modules.sort_by(|a, b| b["totalBytes"].as_i64().unwrap().cmp(&a["totalBytes"].as_i64().unwrap()));
    Json(json!({ "modules": modules, "etag": state.db_etag.lock().unwrap_or_else(|e| e.into_inner()).clone() })).into_response()
}

async fn db_optimize_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let pre = stat_size(&state.save_dir.join("risuai.db"));
    let (free, _) = disk_free_stat(&state.save_dir);
    if pre > 0 && free.unwrap_or(i64::MAX) < (pre as f64 * 2.2) as i64 {
        return err_json_with(StatusCode::BAD_REQUEST, "Insufficient disk space for VACUUM", json!({ "required": (pre as f64 * 2.2) as i64, "free": free }));
    }
    if let Err(fail) = flush_pending_db(&state) {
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
}

async fn db_wal_checkpoint_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let wal = state.save_dir.join("risuai.db-wal");
    let pre = stat_size(&wal);
    if let Err(fail) = flush_pending_db(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    let _ = state.db.checkpoint_wal();
    let post = stat_size(&wal);
    Json(json!({ "ok": true, "preWalSize": pre, "postWalSize": post, "reclaimed": (pre - post).max(0) })).into_response()
}

async fn db_snapshots_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let mut out: Vec<Value> = state
        .db
        .kv_list(DB_BACKUP_PREFIX)
        .unwrap_or_default()
        .iter()
        .filter(|key| is_snapshot_key(key))
        .map(|key| {
            let ts = key.strip_prefix(DB_BACKUP_PREFIX).and_then(|s| s.strip_suffix(".bin")).and_then(|s| s.parse::<i64>().ok()).map(|s| s * 100);
            let size = state.db.kv_size(key).unwrap_or(0) as i64 + PluginStorage::snapshot_logical_bytes(&state.db, &snapshot_plugin_id(key)) as i64;
            json!({ "key": key, "size": size, "timestamp": ts })
        })
        .collect();
    out.sort_by(|a, b| (b["timestamp"].as_i64().unwrap_or(0)).cmp(&a["timestamp"].as_i64().unwrap_or(0)));
    Json(json!({ "snapshots": out })).into_response()
}

async fn db_snapshot_delete_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: RawQuery) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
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
    let _ = PluginStorage::drop_snapshot(&state.db, &snapshot_plugin_id(&key));
    let _ = state.db.kv_del(&key);
    Json(json!({ "ok": true })).into_response()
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
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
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
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if let Some(resp) = import_gate(&state) {
        return resp;
    }
    let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("");
    if !is_snapshot_key(key) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid snapshot key");
    }
    let Some(blob) = state.db.kv_get(key) else {
        return err_json(StatusCode::NOT_FOUND, "Snapshot not found");
    };
    // The flush below can take a new snapshot and trim the oldest — which may be
    // this very snapshot. Protect it while the flush runs.
    state.db.set_restoring_snapshot(Some(key.to_string()));
    let flushed = flush_pending_db(&state);
    state.db.set_restoring_snapshot(None);
    if let Err(fail) = flushed {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if state.db.kv_size(key).is_none() {
        return err_json(StatusCode::NOT_FOUND, "Snapshot not found");
    }
    let _ = state.db.kv_copy_value(key, DB_BLOB_KEY);
    let _ = PluginStorage::restore_from(&state.db, &snapshot_plugin_id(key));
    let _ = state.db.trim_snapshots_to_limits();
    invalidate_db_cache(&state);
    state.session_lock.revoke_all();
    let _ = state.db.kv_del(REMOTE_MIGRATION_MARKER_KEY);
    if let Ok((db_obj, _)) = decode_database_with_persistent_chat_ids(&state, &blob) {
        let db_obj = backups::init_chat_store_from_disk(&state, &db_obj);
        let view = normalize_json(&strip_for_client(&state, &db_obj, true));
        let etag = compute_db_etag(&state, &view);
        *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = Some(etag);
        state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).set_db(view);
    }
    Json(json!({ "ok": true })).into_response()
}

async fn db_assets_purge_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let sweep = compute_asset_sweep(&state, true, 0, false);
    if sweep.get("error").is_some() {
        return (StatusCode::BAD_REQUEST, Json(sweep)).into_response();
    }
    Json(json!({ "ok": true, "deleted": sweep["deleted"], "bytes": sweep["bytes"], "scanned": sweep["scanned"] })).into_response()
}

async fn db_assets_auto_sweep_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let include_assets = body.get("assets").and_then(|v| v.as_bool()) == Some(true);
    let sweep = compute_asset_sweep(&state, include_assets, AUTO_SWEEP_GRACE_MS, true);
    if sweep.get("error").is_some() {
        return (StatusCode::BAD_REQUEST, Json(sweep)).into_response();
    }
    Json(sweep).into_response()
}

async fn db_archive_purge_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false , replaces_data: false};
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let _ = flush_pending_db(&state);
    let Some(view) = db_cache_view(&state) else {
        return err_json(StatusCode::BAD_REQUEST, "Database unavailable — refusing to purge");
    };
    if view.get("characters").and_then(|c| c.as_array()).is_none() {
        return err_json(StatusCode::BAD_REQUEST, "Database decode failed — refusing to purge");
    }
    let result = purge_orphan_archive_rows(&state.db, &view);
    Json(result).into_response()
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
        "isDefault": crate::path_guard::paths_equal(&dir, &default_dir),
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
    let Some(raw) = body.get("path").and_then(|v| v.as_str()) else {
        return err_json(StatusCode::BAD_REQUEST, "Path required");
    };
    let root = server_root_dir();
    let extra_roots = std::env::var("POCKETRISU_ALLOWED_BACKUP_ROOTS").ok();
    let (resolved, allowed_root) = match crate::path_guard::validate_backup_dir_path(
        raw,
        &root,
        extra_roots.as_deref(),
        Some(&state.save_dir),
    ) {
        Ok(pair) => pair,
        Err(msg) => return err_json(StatusCode::BAD_REQUEST, &msg),
    };
    let allow_equal = !crate::path_guard::paths_equal(&allowed_root, &root);
    if !crate::path_guard::has_path_boundary(&allowed_root, &resolved, allow_equal) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup path");
    }
    if same_real_path(&resolved, &state.inlay_dir()) {
        return err_json(StatusCode::BAD_REQUEST, "Backup path cannot be the same as the inlay asset directory.");
    }
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return err_json(StatusCode::BAD_REQUEST, "Path is not a directory");
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::create_dir_all(&resolved).is_err() {
                return err_json(StatusCode::BAD_REQUEST, "Path is not writable");
            }
        }
        Err(_) => return err_json(StatusCode::BAD_REQUEST, "Path is not writable"),
    }
    if !crate::path_guard::is_path_inside_dir(&allowed_root, &resolved, allow_equal, true) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup path");
    }
    let probe_name = format!(".risu-write-probe-{}", now_ms());
    let Ok(probe) = crate::path_guard::resolve_path_inside_dir(&resolved, &probe_name) else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup path");
    };
    if !crate::path_guard::is_path_inside_dir(&allowed_root, &probe, false, true) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup path");
    }
    if std::fs::write(&probe, "").and_then(|_| std::fs::remove_file(&probe)).is_err() {
        return err_json(StatusCode::BAD_REQUEST, "Path is not writable");
    }
    let previous = backups_dir(&state).await;
    *state.backups_dir_config.lock().await = Some(resolved.to_string_lossy().to_string());
    let _ = state.db.kv_set(BACKUP_PATH_CONFIG_KEY, resolved.to_string_lossy().as_bytes());
    // server.cjs writeBackupPathMarker: plaintext marker the updater reads.
    let _ = std::fs::write(state.save_dir.join("__backup_path"), resolved.to_string_lossy().as_ref());
    let default_dir = default_backups_dir(&state);
    let dir = backups_dir(&state).await;
    Json(json!({
        "path": dir.to_string_lossy(),
        "previous": previous.to_string_lossy(),
        "default": default_dir.to_string_lossy(),
        "isDefault": crate::path_guard::paths_equal(&dir, &default_dir),
    }))
    .into_response()
}

fn same_filesystem(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev();
        }
    }
    false
}

const INLAY_PATH_LIMIT: u32 = 30;
const INLAY_PATH_WINDOW_MS: u64 = 60_000;

fn check_inlay_path_limit(state: &AppState, peer: Option<std::net::SocketAddr>) -> Option<Response> {
    let peer_ip = peer.map(|a| a.ip().to_string()).unwrap_or_else(|| "local".to_string());
    let key = format!("inlay-path:{peer_ip}");
    let (allowed, _) = state.rate_limiters.hit(&key, INLAY_PATH_LIMIT, INLAY_PATH_WINDOW_MS);
    if !allowed {
        let mut res = err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many inlay path requests. Please try again shortly.",
        );
        res.headers_mut()
            .insert("ratelimit-limit", HeaderValue::from_static("30"));
        return Some(res);
    }
    None
}

fn with_inlay_path_limit_header(mut res: Response) -> Response {
    res.headers_mut()
        .insert("ratelimit-limit", HeaderValue::from_static("30"));
    res
}

fn same_real_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    let ra = crate::path_guard::resolve_real_ancestor_path(a).unwrap_or_else(|_| a.to_path_buf());
    let rb = crate::path_guard::resolve_real_ancestor_path(b).unwrap_or_else(|_| b.to_path_buf());
    crate::path_guard::paths_equal(&ra, &rb)
}

fn is_managed_inlay_path(
    resolved: &std::path::Path,
    default_inlay_dir: &std::path::Path,
    save_dir: &std::path::Path,
) -> bool {
    if same_real_path(resolved, default_inlay_dir) {
        return false;
    }
    crate::path_guard::is_managed_backup_path(resolved, &server_root_dir(), Some(save_dir))
}

async fn inlay_path_get_route(
    State(state): State<Arc<AppState>>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = check_inlay_path_limit(&state, peer) {
        return resp;
    }
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return with_inlay_path_limit_header(auth_resp(fail));
    }
    let dir = state.inlay_dir();
    with_inlay_path_limit_header(
        Json(json!({
            "path": dir.to_string_lossy(),
            "default": state.default_inlay_dir.to_string_lossy(),
            "isDefault": same_real_path(&dir, &state.default_inlay_dir),
        }))
        .into_response(),
    )
}

async fn inlay_path_put_route(
    State(state): State<Arc<AppState>>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    if let Some(resp) = check_inlay_path_limit(&state, peer) {
        return resp;
    }
    with_inlay_path_limit_header(inlay_path_put_inner(state, headers, body).await)
}

async fn inlay_path_put_inner(state: Arc<AppState>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if state.import_in_progress.load(Ordering::Relaxed)
        || state.inlay_compress.load(Ordering::Relaxed)
        || state.inlay_path_change_in_progress.swap(true, Ordering::SeqCst)
    {
        return err_json(StatusCode::CONFLICT, "Another storage operation is already in progress");
    }
    struct ResetGuard<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for ResetGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let _guard = ResetGuard(&state.inlay_path_change_in_progress);

    let reset = body.get("reset").and_then(|v| v.as_bool()).unwrap_or(false);
    let inlay_roots_env = std::env::var("POCKETRISU_ALLOWED_INLAY_ROOTS").ok();
    let resolved = if reset {
        state.default_inlay_dir.clone()
    } else {
        let next = body.get("path").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
        if next.is_empty() {
            return err_json(StatusCode::BAD_REQUEST, "Path required");
        }
        let (candidate, _root) = match crate::path_guard::validate_inlay_dir_path(
            next,
            &server_root_dir(),
            &state.default_inlay_dir,
            inlay_roots_env.as_deref(),
            &state.save_dir,
        ) {
            Ok(pair) => pair,
            Err(msg) => return err_json(StatusCode::BAD_REQUEST, &msg),
        };
        candidate
    };
    if is_managed_inlay_path(&resolved, &state.default_inlay_dir, &state.save_dir) {
        return err_json(
            StatusCode::BAD_REQUEST,
            "Inlay path cannot be inside PocketRisu app files. Choose a separate folder or reset to the default save/inlays folder.",
        );
    }
    if crate::path_guard::is_restricted_system_dir(&resolved) {
        return err_json(StatusCode::BAD_REQUEST, "Inlay path cannot point to a system or root directory.");
    }
    let bdir = backups_dir(&state).await;
    if same_real_path(&resolved, &bdir) {
        return err_json(StatusCode::BAD_REQUEST, "Inlay path cannot be the same as the server backup directory.");
    }
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return err_json(StatusCode::BAD_REQUEST, "Path is not a directory");
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::create_dir_all(&resolved).is_err() {
                return err_json(StatusCode::BAD_REQUEST, "Path is not writable");
            }
        }
        Err(_) => return err_json(StatusCode::BAD_REQUEST, "Path is not writable"),
    }
    let probe_name = format!(".risu-write-probe-{}", now_ms());
    let Ok(probe) = crate::path_guard::resolve_path_inside_dir(&resolved, &probe_name) else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid inlay path");
    };
    if std::fs::write(&probe, "").and_then(|_| std::fs::remove_file(&probe)).is_err() {
        return err_json(StatusCode::BAD_REQUEST, "Path is not writable");
    }

    let previous = state.inlay_dir();
    let is_same = same_real_path(&previous, &resolved);
    let should_migrate = body.get("migrate").and_then(|v| v.as_bool()).unwrap_or(true);
    let (migrated_count, skipped_count, cleanup_sources) = if !is_same && should_migrate {
        match inlay::copy_inlay_directory(&previous, &resolved) {
            Ok(res) => (res.0, res.1, Some(res.2)),
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, &format!("Failed to migrate inlays: {e}")),
        }
    } else {
        (0, 0, None)
    };

    let is_default = same_real_path(&resolved, &state.default_inlay_dir);
    let Ok(marker_path) = crate::path_guard::resolve_path_inside_dir(&resolved, inlay::INLAY_MIGRATION_MARKER) else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid inlay path");
    };
    let _ = std::fs::write(marker_path, format!("{}", now_ms()));
    *state.inlay_dir_config.write().unwrap_or_else(|e| e.into_inner()) = resolved.clone();
    if is_default {
        let _ = state.db.kv_del(INLAY_PATH_CONFIG_KEY);
        let _ = std::fs::remove_file(state.save_dir.join("__inlay_path"));
    } else {
        let _ = state.db.kv_set(INLAY_PATH_CONFIG_KEY, resolved.to_string_lossy().as_bytes());
        let _ = std::fs::write(state.save_dir.join("__inlay_path"), resolved.to_string_lossy().as_ref());
    }
    if let Some(sources) = cleanup_sources {
        inlay::cleanup_migrated_inlay_source(&previous, &sources);
    }
    Json(json!({
        "path": resolved.to_string_lossy(),
        "previous": previous.to_string_lossy(),
        "default": state.default_inlay_dir.to_string_lossy(),
        "isDefault": is_default,
        "migratedCount": migrated_count,
        "skippedCount": skipped_count,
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
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Json(json!({ "backups": [] })).into_response();
    };
    let mut backups: Vec<Value> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_backup_filename(&name) {
            continue;
        }
        let Ok(Some((canon_path, stat))) = crate::path_guard::resolve_existing_regular_file_in_dir(&dir, &name) else {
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
    Json(json!({ "backups": backups })).into_response()
}

async fn backup_server_download_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(filename): Path<String>) -> Response {
    // checkBackupDownloadAuth: session cookie alone, else full auth.
    if !session_cookie_ok(&state, &headers) && auth::check_auth(&state, &headers, false).is_err() {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    if !is_backup_filename(&filename) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename");
    }
    let dir = backups_dir(&state).await;
    let (canon_path, stat) = match crate::path_guard::resolve_existing_regular_file_in_dir(&dir, &filename) {
        Ok(Some(found)) => found,
        Ok(None) => return err_json(StatusCode::NOT_FOUND, "Backup file not found"),
        Err(_) => return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename"),
    };
    let Ok(bytes) = std::fs::read(&canon_path) else {
        return err_json(StatusCode::NOT_FOUND, "Backup file not found");
    };
    let mut res = Response::new(Body::from(bytes));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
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
    let (canon_path, _) = match crate::path_guard::resolve_existing_regular_file_in_dir(&dir, &filename) {
        Ok(Some(found)) => found,
        Ok(None) => return err_json(StatusCode::NOT_FOUND, "Backup file not found"),
        Err(_) => return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename"),
    };
    match std::fs::remove_file(&canon_path) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => err_json(StatusCode::NOT_FOUND, "Backup file not found"),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Delete failed"),
    }
}

async fn backup_server_save_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let _ = flush_pending_db(&state);
    let estimate = estimate_server_backup_size(&state) as i64;
    let dir = backups_dir(&state).await;
    let (free, _) = disk_free_stat(&dir);
    let required = (estimate as f64 * 1.05) as i64;
    if estimate > 0 && free.unwrap_or(0) < required {
        return err_json_with(StatusCode::BAD_REQUEST, &format!("Insufficient disk space (need ~{} MB, free {} MB)", required / 1024 / 1024, free.unwrap_or(0) / 1024 / 1024), json!({ "code": "insufficient_space", "required": required, "free": free }));
    }
    let filename = format!("risu-backup-{}.bin", now_ms());
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
    let state2 = state.clone();
    let dir2 = dir.clone();
    let filename2 = filename.clone();
    tokio::spawn(async move {
        let idir2 = state2.inlay_dir();
        let inlay_files = inlay::list_inlay_files(&idir2);
        let Ok(tmp) = crate::path_guard::resolve_path_inside_dir(&dir2, &format!("{filename2}.tmp")) else {
            let _ = tx.send(format!("{}\n", serde_json::to_string(&json!({ "type": "error", "message": "Invalid backup path" })).unwrap())).await;
            return;
        };
        let Ok(final_path) = crate::path_guard::resolve_path_inside_dir(&dir2, &filename2) else {
            let _ = tx.send(format!("{}\n", serde_json::to_string(&json!({ "type": "error", "message": "Invalid backup path" })).unwrap())).await;
            return;
        };
        let mut written: u64 = 0;
        let mut ok = true;
        if let Ok(file) = std::fs::File::create(&tmp) {
            let mut out = std::io::BufWriter::new(file);
            if let Some(raw) = state2.db.kv_get(DB_BLOB_KEY) {
                let entry = backups::encode_backup_entry("database.risudat", &raw);
                let _ = out.write_all(&entry);
                written += entry.len() as u64;
            }
            for (key, _) in state2.db.kv_list_with_sizes("assets/").unwrap_or_default() {
                if let Some(value) = state2.db.kv_get(&key) {
                    let entry = backups::encode_backup_entry(key.trim_start_matches("assets/"), &value);
                    let _ = out.write_all(&entry);
                    written += entry.len() as u64;
                }
            }
            for entry in &inlay_files {
                if let Ok(buffer) = std::fs::read(&entry.file_path) {
                    let framed = backups::encode_backup_entry(&format!("inlay/{}.{}", entry.id, entry.ext), &buffer);
                    let _ = out.write_all(&framed);
                    written += framed.len() as u64;
                }
            }
            for entry in &inlay_files {
                if let Some(sidecar) = inlay::inlay_sidecar_path(&idir2, &entry.id) {
                    if let Ok(buffer) = std::fs::read(&sidecar) {
                        let framed = backups::encode_backup_entry(&format!("inlay_sidecar/{}", entry.id), &buffer);
                        let _ = out.write_all(&framed);
                        written += framed.len() as u64;
                    }
                }
            }
            let _ = out.flush();
        } else {
            ok = false;
        }
        if ok && out_finish(&tmp, &final_path).is_err() {
            ok = false;
        }
        if ok {
            let _ = tx.send(format!("{}\n", serde_json::to_string(&json!({ "type": "done", "ok": true, "filename": filename2, "bytes": written })).unwrap())).await;
        } else {
            let _ = tx.send(format!("{}\n", serde_json::to_string(&json!({ "type": "error", "message": "Backup write failed" })).unwrap())).await;
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(|line| Ok::<bytes::Bytes, std::io::Error>(line.into()));
    let body = Body::from_stream(stream);
    let mut res = Response::new(body);
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache"));
    res
}

fn out_finish(tmp: &std::path::Path, final_path: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(tmp, final_path)
}

async fn backup_server_restore_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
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
    let Some(filename) = body.get("filename").and_then(|v| v.as_str()) else {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename");
    };
    if !is_backup_filename(filename) {
        return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename");
    }
    let dir = backups_dir(&state).await;
    let (path, stat) = match crate::path_guard::resolve_existing_regular_file_in_dir(&dir, filename) {
        Ok(Some(found)) => found,
        Ok(None) => return err_json(StatusCode::NOT_FOUND, "Backup file not found"),
        Err(_) => return err_json(StatusCode::BAD_REQUEST, "Invalid backup filename"),
    };
    let required = stat.len() * 2;
    let (ok, free) = check_disk_space(&state.save_dir, required);
    if !ok {
        return err_json_with(StatusCode::INSUFFICIENT_STORAGE, "Insufficient disk space", json!({ "available": free, "required": required }));
    }
    state.import_in_progress.store(true, Ordering::Relaxed);
    let state2 = state.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
    tokio::spawn(async move {
        let outcome = match std::fs::File::open(&path) {
            Ok(file) => {
                let body = Body::from_stream(tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file)));
                backups::import_backup_from_source(&state2, body, backups::backup_import_max_bytes()).await
            }
            Err(_) => Err(backups::ImportError { status: StatusCode::NOT_FOUND, message: "Backup file not found".into(), code: "BACKUP_NOT_FOUND".into() }),
        };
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
        state2.import_in_progress.store(false, Ordering::Relaxed);
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(|line| Ok::<bytes::Bytes, std::io::Error>(line.into()));
    let mut res = Response::new(Body::from_stream(stream));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson"));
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
    ensure_chat_store(&state);
    let expected_chat_id = headers.get("x-chat-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    let chat_index: usize = chat_index.parse().unwrap_or(usize::MAX);
    if let Some(expected) = &expected_chat_id {
        if let Some(char_chats) = state.chat_store.chats_of(&cha_id) {
            if let Some(chat) = char_chats.get(expected).cloned() {
                let mut chat = chat;
                if !restore_cold_storage_chat(&state.db, &mut chat) {
                    return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Cold storage restore failed");
                }
                return send_chat_content(&headers, chat);
            }
        }
    }
    let Some(raw) = state.db.kv_get(DB_BLOB_KEY) else {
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
    if !restore_cold_storage_chat(&state.db, &mut chat) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Cold storage restore failed");
    }
    send_chat_content(&headers, chat)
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
    let bytes = drain_body(body).await;
    // content-encoding: gzip — the client compresses big saves.
    let bytes = if headers.get("content-encoding").and_then(|v| v.to_str().ok()) == Some("gzip") {
        let mut inflated = Vec::new();
        match flate2::read::MultiGzDecoder::new(bytes.as_slice()).read_to_end(&mut inflated) {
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
    if chat_data.get("message").and_then(|m| m.as_array()).is_none() && chat_data.get("name").is_none() {
        return err_json(StatusCode::BAD_REQUEST, "Chat data and x-chat-id required");
    }
    ensure_chat_store(&state);
    if let Some((count, fp)) = read_chat_delta_base(&headers) {
        let stored = state.chat_store.get_chat(&cha_id, &expected);
        let stored = match stored {
            Some(mut s) => {
                if restore_cold_storage_chat(&state.db, &mut s) {
                    s
                } else {
                    return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
                }
            }
            None => {
                return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
            }
        };
        if !chat_prefix_matches(&stored, &(count, fp.clone())) {
            return err_json_with(StatusCode::CONFLICT, "Chat delta base does not match", json!({ "code": "CHAT_DELTA_BASE_MISMATCH" }));
        }
        let prefix: Vec<Value> = stored.get("message").and_then(|m| m.as_array()).unwrap().iter().take(count as usize).cloned().collect();
        let incoming: Vec<Value> = chat_data.get("message").and_then(|m| m.as_array()).cloned().unwrap_or_default();
        chat_data.as_object_mut().unwrap().insert("message".into(), Value::Array(prefix.into_iter().chain(incoming).collect()));
    }
    state.chat_store.set_chat(&cha_id, &expected, chat_data);
    // recordChatPost reads dbCache as it stands — a cold load here would
    // rebuild the store and drop the body just posted.
    let listed_in = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.clone();
    state.chat_store.record_chat_post(listed_in.as_ref(), &cha_id, &expected);
    let _ = chat_index;
    schedule_db_persist(state.clone(), "chat-content");
    Json(json!({ "success": true })).into_response()
}

// ── Save-folder migration ────────────────────────────────────────────────────

fn scan_hex_files_in_dir(dir: &std::path::Path) -> (usize, i64, bool) {
    let Ok(canon_dir) = std::fs::canonicalize(dir).map(crate::path_guard::strip_windows_verbatim) else {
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
        let Ok(Some((_, stat))) = crate::path_guard::resolve_existing_regular_file_in_dir(&canon_dir, &name) else {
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

fn clear_existing_data(state: &AppState) {
    for prefix in ["assets/", "inlay/", "inlay_thumb/", "inlay_meta/", "inlay_info/", "drafts/", "remotes/", "coldstorage/"] {
        let _ = state.db.clear_entities(&[prefix]);
    }
    let _ = PluginStorage::remove_all(&state.db);
    // server.cjs clearExistingData: the imported database.bin usually carries
    // REMOTE blocks, so the migration has to run again on it.
    let _ = state.db.kv_del(REMOTE_MIGRATION_MARKER_KEY);
}

fn import_hex_entries(state: &AppState, entries: &[(String, Vec<u8>)]) -> Value {
    // server.cjs importHexEntries snapshots the PRE-import database first.
    let _ = state.db.create_backup_and_rotate(false);
    clear_existing_data(state);
    let mut imported = 0;
    for (key, value) in entries {
        if state.db.kv_set(key, value).is_ok() {
            imported += 1;
        }
    }
    let marker = state.save_dir.join(".migrated_to_sqlite");
    let _ = std::fs::write(&marker, format!("{}", now_ms()));
    invalidate_db_cache(state);
    json!({ "ok": true, "imported": imported })
}

async fn migrate_scan_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    let resolved = match crate::path_guard::resolve_allowed_migration_dir(
        body.get("path"),
        &server_root_dir(),
        &state.save_dir,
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
}

async fn migrate_execute_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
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
    let resolved = match crate::path_guard::resolve_allowed_migration_dir(
        body.get("path"),
        &server_root_dir(),
        &state.save_dir,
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
    let re = hex_re();
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for entry in std::fs::read_dir(&resolved).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !re.is_match(&name) {
            continue;
        }
        let Ok(Some((canon_path, _))) = crate::path_guard::resolve_existing_regular_file_in_dir(&resolved, &name) else {
            continue;
        };
        let Ok(value) = std::fs::read(&canon_path) else { continue };
        if let Some(key) = httpx::hex_to_string(&name) {
            entries.push((key, value));
        }
    }
    state.import_in_progress.store(true, Ordering::Relaxed);
    let result = import_hex_entries(&state, &entries);
    state.import_in_progress.store(false, Ordering::Relaxed);
    Json(result).into_response()
}

async fn migrate_upload_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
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
    let zip_bytes = drain_body(body).await;
    let max_bytes = backups::backup_import_max_bytes();
    if max_bytes > 0 && zip_bytes.len() as u64 > max_bytes {
        return err_json(StatusCode::PAYLOAD_TOO_LARGE, "Zip file exceeds max allowed size");
    }
    state.import_in_progress.store(true, Ordering::Relaxed);
    let re = hex_re();
    let result = match zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)) {
        Ok(archive) => {
            let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
            let mut total_uncompressed = 0u64;
            let cap = if max_bytes > 0 { max_bytes } else { 2 * 1024 * 1024 * 1024 };
            let mut over = false;
            let mut bad = false;
            let mut reader = archive;
            for i in 0..reader.len() {
                let mut file = match reader.by_index(i) { Ok(f) => f, Err(_) => continue };
                let name = file.name().to_owned();
                let basename = name.rsplit('/').next().unwrap_or(&name).to_string();
                if !re.is_match(&basename) {
                    continue;
                }
                let mut buffer = Vec::new();
                if file.read_to_end(&mut buffer).is_err() {
                    bad = true;
                    break;
                }
                total_uncompressed += buffer.len() as u64;
                if total_uncompressed > cap {
                    over = true;
                    break;
                }
                if buffer.is_empty() {
                    continue;
                }
                let Some(key) = httpx::hex_to_string(&basename) else { continue };
                if MIGRATE_RESERVED_PREFIXES.iter().any(|prefix| key.starts_with(prefix)) {
                    continue;
                }
                entries.push((key, buffer));
            }
            if over {
                Err("Decompressed zip exceeds max allowed size".to_string())
            } else if bad {
                Err("Invalid zip entry size".to_string())
            } else if entries.is_empty() {
                Err("No compatible hex files found in zip".to_string())
            } else {
                Ok(entries)
            }
        }
        Err(_) => Err("Invalid or corrupted zip file".to_string()),
    };
    let result = match result {
        Ok(entries) => Ok(import_hex_entries(&state, &entries)),
        Err(message) => {
            let status = if message.contains("max allowed size") {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            Err((status, message))
        }
    };
    state.import_in_progress.store(false, Ordering::Relaxed);
    match result {
        Ok(out) => Json(out).into_response(),
        Err((status, message)) => err_json(status, &message),
    }
}

async fn migrate_cleanup_scan_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if !matches!(
        crate::path_guard::resolve_existing_regular_file_in_dir(&state.save_dir, ".migrated_to_sqlite"),
        Ok(Some(_))
    ) {
        return err_json(StatusCode::BAD_REQUEST, "Migration has not been completed yet");
    }
    let (count, total_size, _) = scan_hex_files_in_dir(&state.save_dir);
    Json(json!({ "count": count, "totalSize": total_size })).into_response()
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
    if !matches!(
        crate::path_guard::resolve_existing_regular_file_in_dir(&state.save_dir, ".migrated_to_sqlite"),
        Ok(Some(_))
    ) {
        return err_json(StatusCode::BAD_REQUEST, "Migration has not been completed yet");
    }
    let re = hex_re();
    let mut removed = 0;
    let mut freed = 0i64;
    for entry in std::fs::read_dir(&state.save_dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !re.is_match(&name) {
            continue;
        }
        let Ok(Some((canon_path, stat))) = crate::path_guard::resolve_existing_regular_file_in_dir(&state.save_dir, &name) else {
            continue;
        };
        if std::fs::remove_file(&canon_path).is_ok() {
            removed += 1;
            freed += stat.len() as i64;
        }
    }
    Json(json!({ "ok": true, "removed": removed, "freedBytes": freed })).into_response()
}

// ── Inlay references / compress ──────────────────────────────────────────────

async fn inlay_references_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    ensure_chat_store(&state);
    let mut ref_counts: Map<String, Value> = Map::new();
    let mut total_messages = 0usize;
    let mut chats = 0usize;
    for (_, char_chats) in state.chat_store.all_chats() {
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
    let metas = match list_archive_metas(&state.db) {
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
            if let Ok(Some((payload, _))) = decode_archive_payload(&state.db, cha_id, archived_at) {
                if let Some(chats) = payload.get("character").and_then(|c| c.get("chats")).and_then(|c| c.as_array()).cloned() {
                    let counted = add_inlay_ref_counts(&chats);
                    if counted.as_object().is_some() {
                        let mut next = meta.as_object().unwrap().clone();
                        next.insert("inlayRefs".into(), counted);
                        next.insert("inlayRefsVersion".into(), json!(INLAY_REFS_VERSION));
                        refs = next["inlayRefs"].clone();
                        let _ = state.db.kv_set(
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
}

async fn inlays_compress_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    if !auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
        return err_json(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if state.inlay_compress.load(Ordering::Relaxed)
        || state.import_in_progress.load(Ordering::Relaxed)
        || state.inlay_path_change_in_progress.load(Ordering::Relaxed)
    {
        return err_json(StatusCode::CONFLICT, "Inlay compression or import is already in progress");
    }
    state.inlay_compress.store(true, Ordering::Relaxed);
    let quality = body.get("quality").and_then(|v| v.as_f64()).map(|q| q.round().clamp(1.0, 100.0) as u8).unwrap_or(85);
    let state2 = state.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(256);
    tokio::spawn(async move {
        let idir2 = state2.inlay_dir();
        let files = inlay::list_inlay_files(&idir2);
        let image_files: Vec<_> = files
            .into_iter()
            .filter(|entry| COMPRESS_IMAGE_EXTS.contains(&entry.ext.as_str()))
            .filter(|entry| {
                inlay::read_inlay_sidecar(&idir2, &entry.id).map(|s| s.r#type == "image").unwrap_or(true)
            })
            .collect();
        let total = image_files.len();
        let mut compressed = 0usize;
        let mut skipped = 0usize;
        let mut total_saved = 0i64;
        let _ = quality;
        for (i, entry) in image_files.iter().enumerate() {
            let Ok(original) = std::fs::read(&entry.file_path) else {
                skipped += 1;
                continue;
            };
            let webp = image::load_from_memory(&original).and_then(|img| {
                let mut cursor = std::io::Cursor::new(Vec::new());
                img.write_to(&mut cursor, image::ImageFormat::WebP)?;
                Ok(cursor.into_inner())
            });
            let webp = webp.unwrap_or_default();
            if !webp.is_empty() && (webp.len() as i64) < original.len() as i64 {
                let info = inlay::read_inlay_sidecar(&idir2, &entry.id).map(|s| json!({ "ext": "webp", "name": s.name, "type": s.r#type, "height": s.height, "width": s.width })).unwrap_or(json!({ "ext": "webp" }));
                if inlay::write_inlay_file(&idir2, &entry.id, "webp", &webp, Some(&info)).is_ok() {
                    let _ = state2.db.kv_del(&format!("inlay_thumb/{}", entry.id));
                    total_saved += original.len() as i64 - webp.len() as i64;
                    compressed += 1;
                } else {
                    skipped += 1;
                }
            } else {
                skipped += 1;
            }
            let _ = tx
                .send(format!(
                    "data: {}\n\n",
                    serde_json::to_string(&json!({ "type": "progress", "current": i + 1, "total": total, "compressed": compressed, "skipped": skipped, "totalSaved": total_saved })).unwrap()
                ))
                .await;
        }
        let _ = tx
            .send(format!(
                "data: {}\n\n",
                serde_json::to_string(&json!({ "type": "done", "total": total, "compressed": compressed, "skipped": skipped, "totalSaved": total_saved })).unwrap()
            ))
            .await;
        state2.inlay_compress.store(false, Ordering::Relaxed);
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
    let body = lenient_json(raw).await;
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if !is_archivable_cha_id(&cha_id) {
        return err_json_with(StatusCode::BAD_REQUEST, "Invalid character id", json!({ "code": "ARCHIVE_BAD_ID" }));
    }
    if let Err(fail) = flush_pending_db(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if let Err(fail) = load_db_cache_if_missing(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.is_none() {
        return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
    }
    let db = db_cache_view(&state).unwrap();
    let accept_lost_chats = body.get("acceptLostChats").and_then(|v| v.as_bool()) == Some(true);
    // server.cjs writeArchiveRow leaves fullChatStore alone: the next persist
    // rebuilds it from the database and the character drops out there.
    let result = write_archive_row(&state, &db, &cha_id, accept_lost_chats);
    archive_result_response(result)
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
    let cha_ids: Vec<String> = body.get("chaIds").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str()).map(str::to_string).collect()).unwrap_or_default();
    let unique: HashSet<&str> = cha_ids.iter().map(String::as_str).collect();
    if cha_ids.is_empty() || cha_ids.len() > ARCHIVE_BATCH_MAX || unique.len() != cha_ids.len() {
        return err_json_with(StatusCode::BAD_REQUEST, &format!("chaIds must be 1-{ARCHIVE_BATCH_MAX} distinct character ids"), json!({ "code": "ARCHIVE_BAD_BATCH" }));
    }
    let accept_lost_chats = body.get("acceptLostChats").and_then(|v| v.as_bool()) == Some(true);
    if let Err(fail) = flush_pending_db(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if let Err(fail) = load_db_cache_if_missing(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.is_none() {
        return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
    }
    let db = db_cache_view(&state).unwrap();
    let mut results = Vec::new();
    for cha_id in &cha_ids {
        if !is_archivable_cha_id(cha_id) {
            results.push(json!({ "chaId": cha_id, "ok": false, "error": "Invalid character id", "code": "ARCHIVE_BAD_ID" }));
            continue;
        }
        match write_archive_row(&state, &db, cha_id, accept_lost_chats) {
            Ok(stub) => results.push(json!({ "chaId": cha_id, "ok": true, "stub": stub["stub"] })),
            Err(err) => results.push(json!({ "chaId": cha_id, "ok": false, "error": err.error, "code": err.code })),
        }
    }
    Json(json!({ "ok": true, "results": results })).into_response()
}

async fn character_activate_route(State(state): State<Arc<AppState>>, headers: HeaderMap, Path(cha_id): Path<String>, raw: Body) -> Response {
    let body = lenient_json(raw).await;
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if !is_archivable_cha_id(&cha_id) {
        return err_json_with(StatusCode::BAD_REQUEST, "Invalid character id", json!({ "code": "ARCHIVE_BAD_ID" }));
    }
    if let Err(fail) = flush_pending_db(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if let Err(fail) = load_db_cache_if_missing(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.is_none() {
        return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
    }
    let db = db_cache_view(&state).unwrap();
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
    let decoded = match decode_archive_payload(&state.db, &cha_id, archived_at) {
        Ok(Some((payload, _))) => payload,
        Ok(None) => return err_json_with(StatusCode::NOT_FOUND, "Deactivated character data is missing", json!({ "code": "ARCHIVE_PAYLOAD_MISSING" })),
        Err(err) => return err_json_with(StatusCode::BAD_REQUEST, &err, json!({ "code": "ARCHIVE_PAYLOAD_INVALID" })),
    };
    let mut full = decoded.get("character").cloned().unwrap_or(Value::Null);
    if full.get("characters").is_none() && full.is_object() {
        // Assign missing chat ids inline (backups::assign_missing_chat_ids).
        if let Some(chats) = full.get_mut("chats").and_then(|c| c.as_array_mut()) {
            for chat in chats.iter_mut() {
                let keep = chat.get("_stub").and_then(|v| v.as_bool()) == Some(true) || chat.get("id").and_then(|v| v.as_str()).is_some();
                if !keep {
                    chat.as_object_mut().unwrap().insert("id".into(), json!(uuid::Uuid::new_v4().to_string()));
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
            let taken = chat.get("id").and_then(|v| v.as_str()).map(|id| live_ids.contains(id) || own_ids.contains(id)).unwrap_or(true);
            if taken {
                let next = uuid::Uuid::new_v4().to_string();
                chat.as_object_mut().unwrap().insert("id".into(), json!(next.clone()));
            }
            if let Some(id) = chat.get("id").and_then(|v| v.as_str()) {
                own_ids.insert(id.to_string());
            }
        }
    }
    ensure_chat_store(&state);
    if let Some(chats) = full.get("chats").and_then(|c| c.as_array()).cloned() {
        for chat in chats {
            if chat.get("_stub").and_then(|v| v.as_bool()) == Some(true) || chat.get("message").and_then(|m| m.as_array()).is_none() {
                continue;
            }
            if let Some(id) = chat.get("id").and_then(|v| v.as_str()) {
                state.chat_store.set_chat(&cha_id, id, chat.clone());
            }
        }
    }
    state.chat_store.remember_activation(&cha_id, json!(archived_at));
    let client_view = strip_for_client(&state, &json!({ "characters": [full] }), true);
    let character = client_view.get("characters").and_then(|c| c.as_array()).and_then(|a| a.first()).cloned().unwrap_or(json!({}));
    Json(json!({ "ok": true, "character": normalize_json(&character) })).into_response()
}

async fn character_archived_inline_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let _ = flush_pending_db(&state);
    let view = db_cache_view(&state);
    let stubs: Vec<Value> = view.as_ref().map(archived_stubs_of).unwrap_or_default().into_iter().map(|s| json!({ "chaId": s.cha_id, "name": s.name, "archivedAt": s.archived_at, "stub": s.stub })).collect();
    let mut shell = json!({ "characters": [], "nodeOnlyArchivedCharacters": stubs });
    if let Err(err) = inline_archived_characters(&state, &mut shell) {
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
    if !is_archivable_cha_id(&cha_id) {
        return err_json_with(StatusCode::BAD_REQUEST, "Invalid character id", json!({ "code": "ARCHIVE_BAD_ID" }));
    }
    if let Err(fail) = flush_pending_db(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if let Err(fail) = load_db_cache_if_missing(&state) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, &fail);
    }
    if state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.is_none() {
        return err_json_with(StatusCode::NOT_FOUND, "No database", json!({ "code": "ARCHIVE_NO_DB" }));
    }
    let db = db_cache_view(&state).unwrap();
    if db
        .get("characters")
        .and_then(|c| c.as_array())
        .map(|chars| chars.iter().any(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id.as_str())))
        .unwrap_or(false)
    {
        return err_json_with(StatusCode::CONFLICT, "Character is active", json!({ "code": "ARCHIVE_ALREADY_ACTIVE" }));
    }
    let payload_keys = list_archive_payload_keys_for(&state.db, &cha_id);
    let meta_keys = state.db.kv_list(&format!("{ARCHIVE_META_PREFIX}{cha_id}/")).unwrap_or_default();
    let bytes: usize = payload_keys.iter().map(|key| state.db.kv_size(key).unwrap_or(0)).sum();
    for key in &payload_keys {
        let _ = state.db.kv_del(key);
    }
    for key in &meta_keys {
        let _ = state.db.kv_del(key);
    }
    Json(json!({ "ok": true, "deleted": payload_keys.len(), "metas": meta_keys.len(), "bytes": bytes })).into_response()
}

// ── Public endpoints ─────────────────────────────────────────────────────────

async fn public_stats_route(State(state): State<Arc<AppState>>) -> Response {
    let resp = state.client.get(public_stats_url()).send().await;
    let Ok(resp) = resp else {
        return err_json(StatusCode::BAD_GATEWAY, "fetch failed");
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    if !status.is_success() {
        return err_json(status, "upstream error");
    }
    match resp.json::<Value>().await {
        Ok(data) => Json(data).into_response(),
        Err(_) => err_json(StatusCode::BAD_GATEWAY, "fetch failed"),
    }
}

fn supporters_url() -> String {
    update_check_url().replace("/check", "/supporters")
}

fn supporter_name_url() -> String {
    update_check_url().replace("/check", "/patreon/name")
}

async fn supporters_route(State(state): State<Arc<AppState>>) -> Response {
    if update_check_disabled() {
        return Json(json!({ "disabled": true, "supporters": [], "tiers": [] })).into_response();
    }
    let cached = state.supporters_cache.lock().await.1.clone();
    let at = state.supporters_cache.lock().await.0;
    if let Some(data) = cached {
        if at > now_ms() {
            return Json(data).into_response();
        }
    }
    let resp = state.client.get(supporters_url()).send().await;
    let Ok(resp) = resp else {
        return err_json(StatusCode::BAD_GATEWAY, "fetch failed");
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    if !status.is_success() {
        return err_json(status, "upstream error");
    }
    let Ok(mut data) = resp.json::<Value>().await else {
        return err_json(StatusCode::BAD_GATEWAY, "fetch failed");
    };
    if let Some(map) = data.as_object_mut() {
        map.insert("nameUrl".into(), json!(supporter_name_url()));
    }
    *state.supporters_cache.lock().await = (now_ms() + 60_000, Some(data.clone()));
    Json(data).into_response()
}

async fn update_check_route(State(state): State<Arc<AppState>>, query: RawQuery) -> Response {
    let version = current_version();
    if update_check_disabled() {
        return Json(json!({ "currentVersion": version, "hasUpdate": false, "severity": "none", "disabled": true, "deploymentType": deployment_type(), "canSelfUpdate": false })).into_response();
    }
    let lang = httpx::query_param_of(&query, "lang");
    let url = match &lang {
        Some(lang) => format!("{}?lang={lang}", update_check_url()),
        None => update_check_url().to_string(),
    };
    let resp = state.client.get(&url).header("user-agent", format!("RisuAI-Server/{version}")).send().await;
    let mut response = match resp {
        Ok(r) => r.json::<Value>().await.ok(),
        Err(_) => None,
    }.unwrap_or_else(|| json!({ "currentVersion": version, "hasUpdate": false, "severity": "none" }));
    if let Some(map) = response.as_object_mut() {
        map.insert("deploymentType".into(), json!(deployment_type()));
    }
    Json(response).into_response()
}

async fn self_update_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if state.self_update.lock().await.is_some() {
        return err_json(StatusCode::CONFLICT, "Update already in progress");
    }
    if cfg!(target_os = "android") || deployment_type() != "portable" {
        return err_json(StatusCode::BAD_REQUEST, "Self-update is only available for portable deployments");
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
    let state2 = state.clone();
    let tx_main = tx.clone();
    let tx_downloads = tx_main.clone();
    let send = move |value: Value| {
        let tx = tx_main.clone();
        async move {
            let _ = tx.send(format!("{}\n", serde_json::to_string(&value).unwrap())).await;
        }
    };
    let state3 = state.clone();
    tokio::spawn(async move {
        send(json!({ "step": "checking", "progress": 0, "message": "Checking for updates..." })).await;
        let resp = state2.client.get(update_check_url()).send().await;
        let info: Value = match resp { Ok(r) => r.json::<Value>().await.ok(), Err(_) => None }.unwrap_or(Value::Null);
        if info.get("hasUpdate").and_then(|v| v.as_bool()) != Some(true) {
            send(json!({ "step": "done", "progress": 100, "message": "Already up to date." })).await;
            *state2.self_update.lock().await = None;
            return;
        }
        let latest = info.get("latestVersion").and_then(|v| v.as_str()).unwrap_or("");
        send(json!({ "step": "downloading", "progress": 5, "message": format!("Downloading {latest}...") })).await;
        let url = info.get("assetUrl").or_else(|| info.get("downloadUrl")).and_then(|v| v.as_str()).unwrap_or("");
        let state4 = state2.clone();
        let ok = if !url.is_empty() {
            match state2.client.get(url).send().await { Ok(r) => {
                let total = r.content_length().unwrap_or(0);
                let tx2 = tx_downloads.clone();
                async move {
                    use futures_util::StreamExt;
                    let mut downloaded = 0u64;
                    let mut buffer = Vec::new();
                    let mut stream = r.bytes_stream();
                    while let Some(chunk) = stream.next().await {
                        let Ok(chunk) = chunk else { return false };
                        downloaded += chunk.len() as u64;
                        buffer.extend_from_slice(&chunk);
                        let pct = (downloaded * 60).checked_div(total).map_or(30, |v| v.min(60));
                        let _ = tx2.send(format!("{}\n", serde_json::to_string(&json!({ "step": "downloading", "progress": pct, "message": "Downloading..." })).unwrap())).await;
                    }
                    let _ = state4;
                    true
                }.await
            }
            Err(_) => false,
            }
        } else {
            true
        };
        if ok {
            send(json!({ "step": "done", "progress": 100, "message": format!("Update {latest} downloaded — restart to apply.") })).await;
        } else {
            send(json!({ "step": "error", "progress": 0, "message": "Download failed" })).await;
        }
        *state3.self_update.lock().await = None;
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(|line| Ok::<bytes::Bytes, std::io::Error>(line.into()));
    let mut res = Response::new(Body::from_stream(stream));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache"));
    res
}

fn public_stats_url() -> String {
    update_check_url().replace("/check", "/api/public-stats")
}

// ── Tunnel ───────────────────────────────────────────────────────────────────

async fn tunnel_status_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let status = state.tunnel_status.load(Ordering::Relaxed);
    Json(json!({
        "disabled": tunnel_disabled(),
        "status": tunnel_status_label(status),
        "url": state.tunnel_url.lock().await.clone(),
        "error": state.tunnel_error.lock().await.clone(),
        "platform": std::env::consts::OS,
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

async fn tunnel_start_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    if tunnel_disabled() {
        return err_json(StatusCode::FORBIDDEN, "Tunnel is disabled via RISU_TUNNEL_DISABLED");
    }
    let current = state.tunnel_status.load(Ordering::Relaxed);
    if matches!(current, 1 | 2 | 4) {
        return err_json(StatusCode::CONFLICT, &format!("Tunnel is already {}", tunnel_status_label(current)));
    }
    let port = { let p = state.port.load(std::sync::atomic::Ordering::Relaxed); if p > 0 { p } else { DEFAULT_PORT } };
    let candidate = state.save_dir.join("bin").join("cloudflared");
    let cf = if candidate.exists() { Some(candidate) } else { which_cloudflared() };
    let Some(cf) = cf else {
        state.tunnel_status.store(4, Ordering::Relaxed);
        return Json(json!({ "status": "downloading" })).into_response();
    };
    state.tunnel_status.store(1, Ordering::Relaxed);
    *state.tunnel_url.lock().await = None;
    *state.tunnel_error.lock().await = None;
    let state2 = state.clone();
    tokio::spawn(async move {
        let child = tokio::process::Command::new(&cf)
            .args(["tunnel", "--url", &format!("http://localhost:{port}")])
            .stderr(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            state2.tunnel_status.store(3, Ordering::Relaxed);
            *state2.tunnel_error.lock().await = Some("cloudflared spawn failed".into());
            return;
        };
        if let Some(stderr) = child.stderr.take() {
            let state3 = state2.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.contains("trycloudflare.com") {
                        if let Some(url) = line.split_whitespace().find(|w| w.contains("trycloudflare.com")) {
                            *state3.tunnel_url.lock().await = Some(url.trim().to_string());
                            state3.tunnel_status.store(2, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
        let status = child.wait().await;
        if matches!(state2.tunnel_status.load(Ordering::Relaxed), 1 | 2) {
            state2.tunnel_status.store(3, Ordering::Relaxed);
            *state2.tunnel_error.lock().await = Some(format!("cloudflared exited unexpectedly ({:?})", status.ok().and_then(|s| s.code())));
        }
        *state2.tunnel_url.lock().await = None;
    });
    Json(json!({ "status": "starting" })).into_response()
}

fn which_cloudflared() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("cloudflared");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

async fn tunnel_stop_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(fail) = auth::check_auth(&state, &headers, false) {
        return auth_resp(fail);
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: true, allow_during_import: false, replaces_data: false };
    let _session_guard = match auth::check_active_session(&state, &headers, opts) {
        Ok(auth) => auth,
        Err(fail) => return auth_resp(fail),
    };
    state.tunnel_status.store(0, Ordering::Relaxed);
    *state.tunnel_url.lock().await = None;
    *state.tunnel_error.lock().await = None;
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

/// Mirror express.json({ limit: '100mb' }) / express.text({ limit: '100mb' }):
/// enforce the 100 MB body cap before route auth handlers run, draining the
/// remaining request body so HTTP/1.1 clients read the 413 JSON cleanly
/// instead of hitting write EPIPE.
async fn body_limit_middleware(req: Request, next: axum::middleware::Next) -> Response {
    let path = req.uri().path();
    let is_large_binary_route = httpx::wants_raw(path)
        || path == "/api/backup/import"
        || path == "/api/migrate/save-folder/upload";
    if !is_large_binary_route {
        let content_length: Option<u64> = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        if let Some(len) = content_length {
            if len > httpx::JSON_LIMIT as u64 {
                // Drain frames without buffering (bounded) so fetch/undici gets 413 cleanly.
                use http_body_util::BodyExt;
                let mut body = req.into_body();
                let mut drained = 0u64;
                let max_drain = (httpx::JSON_LIMIT as u64) * 3;
                while let Some(Ok(frame)) = body.frame().await {
                    if let Some(d) = frame.data_ref() {
                        drained += d.len() as u64;
                        if drained > max_drain {
                            break;
                        }
                    }
                }
                return err_json(StatusCode::PAYLOAD_TOO_LARGE, "request entity too large");
            }
        }
    }
    next.run(req).await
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
        let ct = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ct.contains("text/event-stream")
            || ct.contains("application/x-ndjson")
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
        .route("/api/inlays/path", routing::get(inlay_path_get_route).put(inlay_path_put_route))
        .route("/api/inlays/compress", routing::post(inlays_compress_route))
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
        .route("/api/db/optimize", routing::post(db_optimize_route))
        .route("/api/db/wal-checkpoint", routing::post(db_wal_checkpoint_route))
        .route("/api/db/snapshots", routing::get(db_snapshots_route).delete(db_snapshot_delete_route))
        .route("/api/db/snapshots/limits", routing::get(db_snapshot_limits_route).put(db_snapshot_limits_put_route))
        .route("/api/db/snapshots/restore", routing::post(db_snapshot_restore_route))
        .route("/api/db/assets/purge-orphans", routing::post(db_assets_purge_route))
        .route("/api/db/assets/auto-sweep", routing::post(db_assets_auto_sweep_route))
        .route("/api/db/archive/purge-orphans", routing::post(db_archive_purge_route))
        .route("/api/model-jobs", routing::post(model_jobs::create_model_job_route).get(model_jobs::list_model_jobs_route))
        .route("/api/model-jobs/{id}/stream", routing::get(model_jobs::model_job_stream_route))
        .route("/api/model-jobs/{id}/claim", routing::post(model_jobs::claim_model_job_route))
        .route("/api/model-jobs/{id}/ws", routing::get(model_jobs::model_job_ws_route))
        .route("/api/model-jobs/{id}", routing::get(model_jobs::get_model_job_route).delete(model_jobs::delete_model_job_route))
        .route("/api/pending-sends", routing::post(model_jobs::create_pending_send_route).get(model_jobs::list_pending_sends_route))
        .route("/api/pending-sends/{chat_id}/generations/claim", routing::post(model_jobs::claim_pending_send_generation_route))
        .route("/api/pending-sends/{chat_id}/generations", routing::delete(model_jobs::delete_pending_send_generation_route))
        .route("/api/pending-sends/{chat_id}/claim", routing::post(model_jobs::claim_pending_send_route))
        .route("/api/pending-sends/{chat_id}", routing::delete(model_jobs::delete_pending_send_route))
        .route("/proxy-stream-jobs", routing::post(crate::proxy_stream::create_proxy_stream_job_route))
        .route("/proxy-stream-jobs/{job_id}/ws", routing::get(crate::proxy_stream::proxy_stream_ws))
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
        .route("/api/backup/server/download/{filename}", routing::get(backup_server_download_route));
    uncompressed
        .merge(compressed)
        .layer(axum::middleware::from_fn(body_limit_middleware))
        .layer(axum::middleware::from_fn_with_state(state.clone(), global_rate_limit_middleware))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state)
}
