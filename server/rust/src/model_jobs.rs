//! Model jobs (model-jobs.cjs): durable server-side recorder relay. The
//! server fetches the provider, streams bytes to the client unchanged and
//! appends them to `save/model-jobs/<id>.journal`; clients recover via HTTP
//! or WS replay. Pending-sends tombstones live beside the jobs table.

use crate::auth::{check_active_session, CheckActiveSessionOpts};
use crate::proxy_stream::{
    normalize_forward_headers, trusted_local_network_origins_async, validate_outbound_target_url, SsrfPolicy, ValidatedTarget,
};
use crate::state::{now_ms, AppState, ModelJobHandle};
use axum::{
    body::Body,
    extract::{State, WebSocketUpgrade},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::{SinkExt, StreamExt};
use rusqlite::params;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;

fn mj_conn(state: &AppState) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
    state.model_jobs.db.lock().unwrap_or_else(|e| e.into_inner())
}

pub const MODEL_JOB_DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub const MODEL_JOB_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const MODEL_JOB_MAX_JOURNAL_BYTES: u64 = 256 * 1024 * 1024;
/// model-jobs.cjs MODEL_JOB_MAX_ACTIVE_JOBS.
pub const MODEL_JOB_MAX_ACTIVE_JOBS: usize = 64;
pub const MODEL_JOB_TAIL_FALLBACK_MS: u64 = 1000;
pub const MODEL_JOB_CLEANUP_INTERVAL_MS: u64 = 10 * 60 * 1000;
pub const MODEL_JOB_MAX_RETAINED_TERMINAL: i64 = 50;
pub const MODEL_JOB_MAX_RETAINED_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const PENDING_SEND_MAX_AGE_MS: u64 = 48 * 60 * 60 * 1000;
const PENDING_SEND_MAX_ENTRIES: i64 = 1000;
const PENDING_SEND_MAX_FIELD_CHARS: usize = 128;
const PENDING_SEND_LIMIT: u32 = 30;
const PENDING_SEND_WINDOW_MS: u64 = 30_000;
const MODEL_JOB_WS_SEND_TIMEOUT_MS: u64 = 15_000;
pub const MODEL_JOB_RATE_LIMIT: u32 = 600;
pub const MODEL_JOB_RATE_WINDOW_MS: u64 = 60_000;

pub fn is_valid_job_id(job_id: &str) -> bool {
    crate::path_guard::is_safe_identifier(job_id, 128)
}

pub fn check_model_job_limit(state: &AppState, peer: Option<std::net::SocketAddr>) -> Option<Response> {
    let ip = peer.map(|a| a.ip().to_string()).unwrap_or_else(|| "local".to_string());
    let key = format!("model-jobs:{ip}");
    let (allowed, _) = state
        .rate_limiters
        .hit(&key, MODEL_JOB_RATE_LIMIT, MODEL_JOB_RATE_WINDOW_MS);
    if !allowed {
        let mut res = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "Too many requests. Please try again later." })),
        )
            .into_response();
        res.headers_mut()
            .insert("ratelimit-limit", HeaderValue::from_static("600"));
        return Some(res);
    }
    None
}

fn with_model_job_limit_header(mut res: Response) -> Response {
    res.headers_mut()
        .insert("ratelimit-limit", HeaderValue::from_static("600"));
    res
}

fn truncate_field(value: &str) -> String {
    value.chars().take(PENDING_SEND_MAX_FIELD_CHARS).collect()
}

pub fn normalize_timeout_ms(timeout_ms: Option<f64>) -> u64 {
    match timeout_ms {
        Some(v) if v.is_finite() && v > 0.0 => (v.floor() as u64).clamp(1, MODEL_JOB_MAX_TIMEOUT_MS),
        _ => MODEL_JOB_DEFAULT_TIMEOUT_MS,
    }
}

pub fn normalize_upstream_headers(input: &Value) -> Vec<(String, String)> {
    let lowered: serde_json::Map<String, Value> = match input.as_object() {
        Some(map) => map.iter().filter(|(_, v)| v.is_string()).map(|(k, v)| (k.to_lowercase(), v.clone())).collect(),
        None => serde_json::Map::new(),
    };
    let mut out = normalize_forward_headers(&Value::Object(lowered));
    out.push(("accept-encoding".to_string(), "identity".to_string()));
    out
}

pub fn open_schema_conn(conn: &rusqlite::Connection) {
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS model_jobs (
            id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, character_id TEXT, generation_id TEXT,
            adapter_kind TEXT, model TEXT, model_label TEXT, target_origin TEXT,
            kind TEXT NOT NULL DEFAULT 'main', streaming INTEGER NOT NULL DEFAULT 0,
            decoupled_streaming INTEGER NOT NULL DEFAULT 0, escape_output INTEGER NOT NULL DEFAULT 0,
            input_tokens INTEGER, output_tokens INTEGER, max_context INTEGER,
            status TEXT NOT NULL, upstream_status INTEGER, content_type TEXT, error TEXT,
            created_at INTEGER NOT NULL, ended_at INTEGER, bytes INTEGER NOT NULL DEFAULT 0,
            claimed INTEGER NOT NULL DEFAULT 0)",
        [],
    );
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN character_id TEXT", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN model TEXT", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN model_label TEXT", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN target_origin TEXT", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN input_tokens INTEGER", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN output_tokens INTEGER", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN max_context INTEGER", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN decoupled_streaming INTEGER NOT NULL DEFAULT 0", []);
    let _ = conn.execute("ALTER TABLE model_jobs ADD COLUMN escape_output INTEGER NOT NULL DEFAULT 0", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_model_jobs_chat ON model_jobs(chat_id, status)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_model_jobs_char ON model_jobs(character_id, status)", []);
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS pending_sends (
            chat_id TEXT PRIMARY KEY, generation_id TEXT, created_at INTEGER NOT NULL)",
        [],
    );
}

pub fn journal_path(state: &AppState, job_id: &str) -> Result<PathBuf, &'static str> {
    if !is_valid_job_id(job_id) {
        return Err("Invalid model job id");
    }
    let resolved = crate::path_guard::resolve_path_inside_dir(
        &state.model_jobs.journal_dir,
        &format!("{job_id}.journal"),
    )
    .map_err(|_| "Model job journal path escapes journal directory")?;
    if std::fs::symlink_metadata(&resolved).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("Model job journal path cannot be a symlink");
    }
    Ok(resolved)
}

fn row_to_json(row: &rusqlite::Row, active: Option<&ModelJobHandle>) -> Value {
    let text: fn(&rusqlite::Row, &str) -> Option<String> = |row, name| row.get(name).ok();
    let int: fn(&rusqlite::Row, &str) -> Option<i64> = |row, name| row.get(name).ok();
    let bytes = active.map(|h| h.size.load(Ordering::Relaxed)).or_else(|| int(row, "bytes").map(|b| b as u64)).unwrap_or(0);
    let mut out = json!({
        "id": text(row, "id").unwrap_or_default(),
        "chatId": text(row, "chat_id").unwrap_or_default(),
        "kind": text(row, "kind").unwrap_or_else(|| "main".into()),
        "streaming": int(row, "streaming").unwrap_or(0) != 0,
        "decoupledStreaming": int(row, "decoupled_streaming").unwrap_or(0) != 0,
        "escapeOutput": int(row, "escape_output").unwrap_or(0) != 0,
        "status": text(row, "status").unwrap_or_default(),
        "createdAt": int(row, "created_at").unwrap_or(0),
        "bytes": bytes,
        "claimed": int(row, "claimed").unwrap_or(0) != 0,
    });
    let map = out.as_object_mut().unwrap();
    for (json_key, column) in [
        ("characterId", "character_id"),
        ("generationId", "generation_id"),
        ("adapterKind", "adapter_kind"),
        ("model", "model"),
        ("modelLabel", "model_label"),
        ("targetOrigin", "target_origin"),
        ("contentType", "content_type"),
        ("error", "error"),
    ] {
        if let Some(v) = text(row, column).filter(|v| !v.is_empty() || json_key == "error") {
            map.insert(json_key.into(), json!(v));
        }
    }
    for (json_key, column) in [
        ("upstreamStatus", "upstream_status"),
        ("endedAt", "ended_at"),
        ("inputTokens", "input_tokens"),
        ("outputTokens", "output_tokens"),
        ("maxContext", "max_context"),
    ] {
        if let Some(v) = int(row, column) {
            map.insert(json_key.into(), json!(v));
        }
    }
    out
}

pub fn get_job(state: &AppState, job_id: &str) -> Option<Value> {
    if !is_valid_job_id(job_id) {
        return None;
    }
    let conn = mj_conn(state);
    let handles = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner());
    let row = conn
        .query_row(
            "SELECT id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, decoupled_streaming, escape_output, input_tokens, output_tokens, max_context, status, upstream_status, content_type, error, created_at, ended_at, bytes, claimed FROM model_jobs WHERE id = ?1",
            params![job_id],
            |r| Ok(row_to_json(r, handles.get(job_id).map(|h| &**h))),
        )
        .ok();
    drop(handles);
    drop(conn);
    row
}

pub fn list_jobs(state: &AppState, filter: &str) -> Option<Vec<Value>> {
    let sql = if filter == "active" {
        "SELECT id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, decoupled_streaming, escape_output, input_tokens, output_tokens, max_context, status, upstream_status, content_type, error, created_at, ended_at, bytes, claimed FROM model_jobs WHERE status = 'running' AND kind = 'main' ORDER BY created_at DESC"
    } else if filter == "unclaimed" {
        "SELECT id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, decoupled_streaming, escape_output, input_tokens, output_tokens, max_context, status, upstream_status, content_type, error, created_at, ended_at, bytes, claimed FROM model_jobs WHERE status IN ('done','failed') AND claimed = 0 AND kind = 'main' ORDER BY created_at ASC"
    } else {
        return None;
    };
    let conn = mj_conn(state);
    let map = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner());
    let rows: Vec<Value> = conn
        .prepare_cached(sql)
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok(row_to_json(r, map.get(&r.get::<_, String>(0)?).map(|h| &**h))))
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
        })
        .unwrap_or_default();
    Some(rows)
}

pub fn mark_running_jobs_failed(state: &AppState, reason: &str) {
    let conn = mj_conn(state);
    let _ = conn.execute("UPDATE model_jobs SET status = 'failed', error = ?1, ended_at = ?2 WHERE status = 'running'", params![reason, now_ms() as i64]);
}

pub fn model_job_cleanup_interval_ms() -> u64 {
    std::env::var("POCKETRISU_MODEL_JOB_CLEANUP_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 50)
        .unwrap_or(MODEL_JOB_CLEANUP_INTERVAL_MS)
}

pub fn model_job_retention_ms() -> u64 {
    std::env::var("POCKETRISU_MODEL_JOB_RETENTION_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(MODEL_JOB_MAX_RETAINED_AGE_MS)
}

pub fn cleanup_terminal_jobs(state: &AppState) {
    let conn = mj_conn(state);
    let retention_ms = model_job_retention_ms() as i64;
    let expired: Vec<String> = conn
        .prepare("SELECT id FROM model_jobs WHERE status IN ('done','failed','aborted') AND (claimed = 1 OR kind = 'aux' OR status = 'aborted') AND ended_at < ?1")
        .and_then(|mut s| s.query_map(params![now_ms() as i64 - retention_ms], |r| r.get(0)).map(|rows| rows.filter_map(|r| r.ok()).collect()))
        .unwrap_or_default();
    let overflow: Vec<String> = conn
        .prepare("SELECT id FROM model_jobs WHERE status IN ('done','failed','aborted') ORDER BY (CASE WHEN claimed = 0 AND kind = 'main' AND status != 'aborted' THEN 0 ELSE 1 END) ASC, ended_at DESC LIMIT -1 OFFSET ?1")
        .and_then(|mut s| s.query_map(params![MODEL_JOB_MAX_RETAINED_TERMINAL], |r| r.get(0)).map(|rows| rows.filter_map(|r| r.ok()).collect()))
        .unwrap_or_default();
    let ids: std::collections::HashSet<String> = expired.into_iter().chain(overflow).collect();
    for id in ids {
        let _ = conn.execute("DELETE FROM model_jobs WHERE id = ?1", params![id]);
        if let Ok(path) = journal_path(state, &id) {
            let _ = std::fs::remove_file(path);
        }
    }
    if let Ok(known_ids) = conn.prepare("SELECT id FROM model_jobs").and_then(|mut s| {
        s.query_map([], |r| r.get::<_, String>(0))
            .map(|rows| rows.filter_map(|r| r.ok()).collect::<std::collections::HashSet<String>>())
    }) {
        if let Ok(entries) = std::fs::read_dir(&state.model_jobs.journal_dir) {
            for entry in entries.flatten() {
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else { continue };
                let Some(job_id) = name_str.strip_suffix(".journal") else { continue };
                if !known_ids.contains(job_id) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
    let _ = conn.execute("DELETE FROM pending_sends WHERE created_at < ?1", params![now_ms() as i64 - PENDING_SEND_MAX_AGE_MS as i64]);
    let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
}

// ── SSRF policy ──────────────────────────────────────────────────────────────
// Delegated to `crate::proxy_stream` (`validate_outbound_target_url` +
// `trusted_local_network_origins` + `ValidatedTarget::build_pinned_client`) so
// proxy endpoints and model jobs share one audited, pinned SSRF policy.

pub struct CreateJobArgs<'a> {
    pub target_url: &'a str,
    pub method: &'a str,
    pub headers: Value,
    pub body: Option<&'a str>,
    pub chat_id: &'a str,
    pub character_id: Option<&'a str>,
    pub generation_id: Option<&'a str>,
    pub adapter_kind: Option<&'a str>,
    pub model: Option<&'a str>,
    pub model_label: Option<&'a str>,
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub max_context: Option<f64>,
    pub kind: &'a str,
    pub streaming: bool,
    pub decoupled_streaming: bool,
    pub escape_output: bool,
    pub timeout_ms: Option<f64>,
}

pub struct CreateJobResult {
    pub status: StatusCode,
    pub body: Value,
    pub job_id: Option<String>,
    pub validated: Option<ValidatedTarget>,
}

pub async fn create_job(state: &Arc<AppState>, args: &CreateJobArgs<'_>) -> CreateJobResult {
    let fail = |status, body| CreateJobResult { status, body, job_id: None, validated: None };
    if args.chat_id.is_empty() {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": "chatId is required" }));
    }
    let allow_private_origins = trusted_local_network_origins_async(state).await;
    let policy = SsrfPolicy {
        allow_private_origins: &allow_private_origins,
        self_port: state.port.load(Ordering::Relaxed),
        redirect_hop: false,
    };
    let validated = match validate_outbound_target_url(args.target_url, &policy).await {
        Ok(v) => v,
        Err(err) => return fail(err.status, json!({ "error": err.message })),
    };
    let method = args.method.to_uppercase();
    if method != "POST" {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": "Invalid method" }));
    }
    let kind = if args.kind == "aux" { "aux" } else { "main" };
    {
        let active = state
            .model_jobs
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|h| h.status.load(Ordering::Relaxed) == 0)
            .count();
        if active >= MODEL_JOB_MAX_ACTIVE_JOBS {
            return fail(StatusCode::TOO_MANY_REQUESTS, json!({ "error": "Too many active model jobs" }));
        }
    }
    let chat_id = truncate_field(args.chat_id);
    let character_id = args.character_id.map(str::trim).filter(|s| !s.is_empty()).map(truncate_field);
    let conn = mj_conn(state);
    if kind == "main" {
        let running: Option<(String, Option<String>)> = conn
            .query_row("SELECT id, generation_id FROM model_jobs WHERE chat_id = ?1 AND status = 'running' AND kind = 'main' LIMIT 1", params![&chat_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        if let Some((job_id, generation_id)) = running {
            return fail(
                StatusCode::CONFLICT,
                json!({ "error": "A job is already running for this chat", "reason": "chat", "jobId": job_id, "chatId": &chat_id, "generationId": generation_id, "wsStream": true }),
            );
        }
        if let Some(character_id) = &character_id {
            let running: Option<(String, String, Option<String>)> = conn
                .query_row("SELECT id, chat_id, generation_id FROM model_jobs WHERE character_id = ?1 AND status = 'running' AND kind = 'main' LIMIT 1", params![character_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .ok();
            if let Some((job_id, chat_id, generation_id)) = running {
                return fail(
                    StatusCode::CONFLICT,
                    json!({ "error": "A job is already running for this character", "reason": "character", "jobId": job_id, "chatId": chat_id, "generationId": generation_id, "wsStream": true }),
                );
            }
        }
    }
    let job_id = uuid::Uuid::new_v4().to_string();
    let trunc = |v: Option<&str>| v.map(|v| v.chars().take(128).collect::<String>());
    let round = |v: Option<f64>| v.map(|v| (v.max(0.0)).round() as i64);
    let target_origin = format!("{}{}", validated.url.origin().ascii_serialization(), validated.url.path());
    // model-jobs.cjs: touch the journal (0600) BEFORE the 'running' row, so an
    // open failure cannot strand a zombie job without a journal.
    let journal = match journal_path(state, &job_id) {
        Ok(p) => p,
        Err(err) => return fail(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err })),
    };
    if let Err(err) = crate::db::create_private_file(&journal) {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": format!("Failed to create model job journal: {err}") }));
    }
    if let Err(err) = conn.execute(
        "INSERT INTO model_jobs (id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, decoupled_streaming, escape_output, input_tokens, output_tokens, max_context, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'running', ?16)",
        params![
            job_id,
            chat_id,
            character_id,
            trunc(args.generation_id),
            trunc(args.adapter_kind),
            trunc(args.model),
            trunc(args.model_label),
            target_origin,
            kind,
            if args.streaming { 1 } else { 0 },
            if args.decoupled_streaming { 1 } else { 0 },
            if args.escape_output { 1 } else { 0 },
            round(args.input_tokens),
            round(args.output_tokens),
            round(args.max_context),
            now_ms() as i64,
        ],
    ) {
        let _ = std::fs::remove_file(&journal);
        return fail(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": format!("Failed to persist model job: {err}") }));
    }
    // Register the in-memory handle BEFORE releasing the DB lock
    // so DELETE /api/model-jobs/:id and readers never race handle registration.
    let handle = Arc::new(ModelJobHandle {
        status: std::sync::atomic::AtomicU8::new(0),
        size: std::sync::atomic::AtomicU64::new(0),
        abort: tokio_util::sync::CancellationToken::new(),
        updated_at: std::sync::atomic::AtomicU64::new(now_ms()),
        notify: Arc::new(tokio::sync::Notify::new()),
    });
    state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).insert(job_id.clone(), handle);
    drop(conn);
    CreateJobResult {
        status: StatusCode::OK,
        body: json!({ "jobId": job_id, "wsStream": true }),
        job_id: Some(job_id),
        validated: Some(validated),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_run_job(
    state: Arc<AppState>,
    handle: Arc<ModelJobHandle>,
    job_id: String,
    validated: ValidatedTarget,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout_ms: u64,
) {
    tokio::spawn(async move {
        run_job(&state, &handle, &job_id, validated, method, headers, body, timeout_ms).await;
    });
}

struct FinalizeGuard<'a> {
    state: &'a AppState,
    job_id: &'a str,
    handle: &'a ModelJobHandle,
    finalized: bool,
}

impl Drop for FinalizeGuard<'_> {
    fn drop(&mut self) {
        if !self.finalized {
            let status = if self.handle.abort.is_cancelled() { "aborted" } else { "failed" };
            let msg = if status == "aborted" { None } else { Some("Model job task terminated unexpectedly".to_string()) };
            finalize(self.state, self.job_id, status, msg, self.handle);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    state: &Arc<AppState>,
    handle: &ModelJobHandle,
    job_id: &str,
    initial_validated: ValidatedTarget,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout_ms: u64,
) {
    let mut guard = FinalizeGuard { state, job_id, handle, finalized: false };
    let abort = handle.abort.clone();
    let Ok(path) = journal_path(state, job_id) else {
        finalize(state, job_id, "failed", Some("Invalid model job id".into()), handle);
        guard.finalized = true;
        return;
    };
    let parsed_method = Method::from_bytes(method.as_bytes()).unwrap_or(Method::POST);
    // Re-validate & re-pin at send time because Local Network Mode settings or DNS
    // can have changed since job creation.
    let allow_private_origins = trusted_local_network_origins_async(state).await;
    let policy = SsrfPolicy {
        allow_private_origins: &allow_private_origins,
        self_port: state.port.load(Ordering::Relaxed),
        redirect_hop: false,
    };
    let validated = match validate_outbound_target_url(initial_validated.url.as_str(), &policy).await {
        Ok(validated) => validated,
        Err(err) => {
            finalize(state, job_id, "failed", Some(err.message), handle);
            guard.finalized = true;
            return;
        }
    };
    let idle_dur = std::time::Duration::from_millis(timeout_ms);
    let deadline_at = tokio::time::Instant::now() + idle_dur;
    let client = match validated.build_pinned_client(Some(idle_dur), true) {
        Ok(c) => c,
        Err(err) => {
            finalize(state, job_id, "failed", Some(err), handle);
            guard.finalized = true;
            return;
        }
    };
    let mut req = client.request(parsed_method, validated.url.as_str());
    for (k, v) in &headers {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            req = req.header(name, val);
        }
    }
    if let Some(body) = body {
        req = req.body(body);
    }
    let resp = tokio::select! {
        res = tokio::time::timeout_at(deadline_at, req.send()) => match res {
            Ok(inner) => inner,
            Err(_) => {
                finalize(state, job_id, "failed", Some(format!("Upstream stream timed out after {timeout_ms}ms")), handle);
                guard.finalized = true;
                return;
            }
        },
        _ = abort.cancelled() => {
            finalize(state, job_id, "aborted", None, handle);
            guard.finalized = true;
            return;
        }
    };
    let resp = match resp {
        Ok(resp) => resp,
        Err(err) => {
            if abort.is_cancelled() {
                finalize(state, job_id, "aborted", None, handle);
            } else {
                finalize(state, job_id, "failed", Some(format!("Upstream request failed: {}", err.without_url())), handle);
            }
            guard.finalized = true;
            return;
        }
    };
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(str::to_string);
    {
        let conn = mj_conn(state);
        let _ = conn.execute(
            "UPDATE model_jobs SET upstream_status = ?1, content_type = ?2 WHERE id = ?3",
            params![resp.status().as_u16() as i64, content_type, job_id],
        );
    }
    if abort.is_cancelled() {
        finalize(state, job_id, "aborted", None, handle);
        guard.finalized = true;
        return;
    }
    handle.updated_at.store(now_ms(), Ordering::Relaxed);
    handle.notify.notify_waiters();
    let mut open_opts = tokio::fs::OpenOptions::new();
    open_opts.append(true).create(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let mut file = match open_opts.open(&path).await {
        Ok(file) => file,
        Err(_) => {
            finalize(state, job_id, "failed", Some("Journal open failed".into()), handle);
            guard.finalized = true;
            return;
        }
    };
    let mut stream = resp.bytes_stream();
    let mut error: Option<String> = None;
    loop {
        tokio::select! {
            chunk = tokio::time::timeout_at(deadline_at, stream.next()) => match chunk {
                Ok(Some(Ok(bytes))) if !bytes.is_empty() => {
                    let next = handle.size.load(Ordering::Relaxed) + bytes.len() as u64;
                    if next > MODEL_JOB_MAX_JOURNAL_BYTES {
                        error = Some(format!("Model job journal exceeded max size ({MODEL_JOB_MAX_JOURNAL_BYTES} bytes)"));
                        break;
                    }
                    if file.write_all(&bytes).await.is_err() {
                        error = Some("Journal write failed".into());
                        break;
                    }
                    let _ = file.flush().await;
                    handle.size.store(next, Ordering::Relaxed);
                    handle.updated_at.store(now_ms(), Ordering::Relaxed);
                    handle.notify.notify_waiters();
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(err))) => {
                    error = Some(format!("{}", err.without_url()));
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    error = Some(format!("Upstream stream timed out after {timeout_ms}ms"));
                    break;
                }
            },
            _ = abort.cancelled() => {
                let _ = file.flush().await;
                finalize(state, job_id, "aborted", None, handle);
                guard.finalized = true;
                return;
            }
        }
    }
    let _ = file.flush().await;
    let status = if error.is_none() { "done" } else if abort.is_cancelled() { "aborted" } else { "failed" };
    finalize(state, job_id, status, error, handle);
    guard.finalized = true;
}

fn finalize(state: &AppState, job_id: &str, status: &str, error: Option<String>, handle: &ModelJobHandle) {
    {
        let conn = mj_conn(state);
        let _ = conn.execute(
            "UPDATE model_jobs SET status = ?1, error = ?2, ended_at = ?3, bytes = ?4 WHERE id = ?5 AND status = 'running'",
            params![status, error, now_ms() as i64, handle.size.load(Ordering::Relaxed) as i64, job_id],
        );
    }
    handle.status.store(if status == "done" { 1 } else { 2 }, Ordering::Relaxed);
    handle.updated_at.store(now_ms(), Ordering::Relaxed);
    handle.notify.notify_waiters();
    state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).remove(job_id);
}

pub fn claim_job(state: &AppState, job_id: &str) -> (StatusCode, Value) {
    if !is_valid_job_id(job_id) {
        return (StatusCode::BAD_REQUEST, json!({ "error": "Invalid job id" }));
    }
    let conn = mj_conn(state);
    let row: Option<String> = conn.query_row("SELECT status FROM model_jobs WHERE id = ?1", params![job_id], |r| r.get(0)).ok();
    let Some(status) = row else {
        return (StatusCode::NOT_FOUND, json!({ "error": "Job not found" }));
    };
    if status == "running" {
        return (StatusCode::CONFLICT, json!({ "error": "Job is still running" }));
    }
    let _ = conn.execute("UPDATE model_jobs SET claimed = 1 WHERE id = ?1", params![job_id]);
    (StatusCode::OK, json!({ "success": true }))
}

pub fn delete_job(state: &AppState, job_id: &str) -> (StatusCode, Value) {
    if !is_valid_job_id(job_id) {
        return (StatusCode::BAD_REQUEST, json!({ "error": "Invalid job id" }));
    }
    let conn = mj_conn(state);
    let running: Option<(String, String)> = conn
        .query_row("SELECT id, status FROM model_jobs WHERE id = ?1", params![job_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    let Some((row_id, status)) = running else {
        return (StatusCode::NOT_FOUND, json!({ "error": "Job not found" }));
    };
    let active = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).remove(&row_id);
    if let Some(handle) = active {
        handle.abort.cancel();
        let _ = conn.execute(
            "UPDATE model_jobs SET status = 'aborted', error = NULL, ended_at = ?1, bytes = ?2 WHERE id = ?3 AND status = 'running'",
            params![now_ms() as i64, handle.size.load(Ordering::Relaxed) as i64, row_id],
        );
        handle.status.store(2, Ordering::Relaxed);
        handle.updated_at.store(now_ms(), Ordering::Relaxed);
        handle.notify.notify_waiters();
        return (StatusCode::OK, json!({ "success": true, "aborted": status == "running" }));
    }
    let _ = conn.execute("DELETE FROM model_jobs WHERE id = ?1", params![row_id]);
    if let Ok(path) = journal_path(state, &row_id) {
        let _ = std::fs::remove_file(path);
    }
    (StatusCode::OK, json!({ "success": true, "deleted": true }))
}

fn job_handle(state: &AppState, job_id: &str) -> Option<Arc<ModelJobHandle>> {
    state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).get(job_id).cloned()
}

fn job_headers(_state: &AppState, job: &Value, extra_status: Option<i64>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let content_type = job.get("contentType").and_then(|v| v.as_str()).unwrap_or("application/octet-stream");
    headers.insert("content-type", HeaderValue::from_str(content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("cache-control", HeaderValue::from_static("no-cache, no-transform"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Some(id) = job.get("id").and_then(|v| v.as_str()) {
        headers.insert("x-model-job-id", HeaderValue::from_str(id).unwrap());
    }
    if let Some(status) = job.get("status").and_then(|v| v.as_str()) {
        headers.insert("x-model-job-status", HeaderValue::from_str(status).unwrap());
    }
    if let Some(upstream) = extra_status.or_else(|| job.get("upstreamStatus").and_then(|v| v.as_i64())) {
        headers.insert("x-model-job-upstream-status", HeaderValue::from_str(&upstream.to_string()).unwrap());
    }
    headers
}

/// streamJob: journal replay + live tail as one streaming response.
pub async fn stream_job(state: Arc<AppState>, job_id: String) -> Response {
    if !is_valid_job_id(&job_id) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response();
    }
    let Some(job) = get_job(&state, &job_id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response();
    };
    // Wait for upstream response headers (bounded by the job's own timeout).
    let mut job = job;
    while job.get("status").and_then(|v| v.as_str()) == Some("running") && job.get("upstreamStatus").is_none() {
        let handle = job_handle(&state, &job_id);
        let notified = handle.as_ref().map(|h| h.notify.notified());
        tokio::pin!(notified);
        if let Some(n) = notified.as_mut().as_pin_mut() {
            n.enable();
        }
        let next = get_job(&state, &job_id);
        match next {
            Some(next) => job = next,
            None => return (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response(),
        }
        if job.get("status").and_then(|v| v.as_str()) != Some("running") || job.get("upstreamStatus").is_some() {
            break;
        }
        match notified.as_pin_mut() {
            Some(n) => {
                tokio::select! {
                    _ = n => {}
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                }
            }
            None => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
        }
    }
    let row_id = job.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if journal_path(&state, &row_id).is_err() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response();
    }
    let headers = job_headers(&state, &job, None);
    let body = Body::from_stream(journal_stream(state.clone(), row_id).map(Ok::<_, std::io::Error>));
    let mut out = Response::new(body);
    *out.status_mut() = StatusCode::OK;
    *out.headers_mut() = headers;
    out
}

fn journal_stream(state: Arc<AppState>, job_id: String) -> impl futures_util::Stream<Item = bytes::Bytes> {
    let (tx, rx) = mpsc::channel::<bytes::Bytes>(16);
    tokio::spawn(async move {
        let Ok(path) = journal_path(&state, &job_id) else { return };
        let Ok(mut file) = tokio::fs::File::open(&path).await else { return };
        let mut saw_terminal = false;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let handle = job_handle(&state, &job_id);
            let notified = handle.as_ref().map(|h| h.notify.notified());
            tokio::pin!(notified);
            if let Some(n) = notified.as_mut().as_pin_mut() {
                n.enable();
            }
            match file.read(&mut buf).await {
                Ok(0) => {
                    if saw_terminal {
                        break;
                    }
                    if job_handle(&state, &job_id).is_none() {
                        saw_terminal = true;
                        continue;
                    }
                    match notified.as_pin_mut() {
                        Some(n) => {
                            tokio::select! {
                                _ = n => {}
                                _ = tokio::time::sleep(std::time::Duration::from_millis(MODEL_JOB_TAIL_FALLBACK_MS)) => {}
                                _ = tx.closed() => break,
                            }
                        }
                        None => {
                            saw_terminal = true;
                            continue;
                        }
                    }
                }
                Ok(n) => {
                    let chunk = bytes::Bytes::copy_from_slice(&buf[..n]);
                    tokio::select! {
                        res = tx.send(chunk) => if res.is_err() { break },
                        _ = tx.closed() => break,
                    }
                }
                Err(_) => break,
            }
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

// ── Routes ───────────────────────────────────────────────────────────────────

pub async fn create_model_job_route(
    State(state): State<Arc<AppState>>,
    remote: crate::httpx::MaybeConnectInfo,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, remote.0) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    let body = body.0;
    if body.get("body").is_some_and(|v| !v.is_null() && !v.is_string()) {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "body must be a string" }))).into_response());
    }
    let args = CreateJobArgs {
        target_url: body.get("targetUrl").and_then(|v| v.as_str()).unwrap_or(""),
        method: body.get("method").and_then(|v| v.as_str()).unwrap_or("POST"),
        headers: body.get("headers").cloned().unwrap_or(json!({})),
        body: body.get("body").and_then(|v| v.as_str()),
        chat_id: body.get("chatId").and_then(|v| v.as_str()).unwrap_or(""),
        character_id: body.get("characterId").and_then(|v| v.as_str()),
        generation_id: body.get("generationId").and_then(|v| v.as_str()),
        adapter_kind: body.get("adapterKind").and_then(|v| v.as_str()),
        model: body.get("model").and_then(|v| v.as_str()),
        model_label: body.get("modelLabel").and_then(|v| v.as_str()),
        input_tokens: body.get("inputTokens").and_then(|v| v.as_f64()),
        output_tokens: body.get("outputTokens").and_then(|v| v.as_f64()),
        max_context: body.get("maxContext").and_then(|v| v.as_f64()),
        kind: body.get("kind").and_then(|v| v.as_str()).unwrap_or("main"),
        streaming: body.get("streaming").and_then(|v| v.as_bool()).unwrap_or(false),
        decoupled_streaming: body.get("decoupledStreaming").and_then(|v| v.as_bool()).unwrap_or(false),
        escape_output: body.get("escapeOutput").and_then(|v| v.as_bool()).unwrap_or(false),
        timeout_ms: body.get("timeoutMs").and_then(|v| v.as_f64()),
    };
    let result = create_job(&state, &args).await;
    if let (Some(job_id), Some(validated)) = (result.job_id.clone(), result.validated) {
        if let Some(handle) = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).get(&job_id[..]).cloned() {
            spawn_run_job(
                state.clone(),
                handle,
                job_id,
                validated,
                "POST".into(),
                normalize_upstream_headers(&args.headers),
                args.body.map(str::to_string),
                normalize_timeout_ms(args.timeout_ms),
            );
        }
    }
    with_model_job_limit_header((result.status, Json(result.body)).into_response())
}

pub async fn list_model_jobs_route(
    State(state): State<Arc<AppState>>,
    remote: crate::httpx::MaybeConnectInfo,
    headers: HeaderMap,
    query: axum::extract::RawQuery,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, remote.0) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    let q = crate::httpx::query_json(&query);
    let flag = |name: &str| matches!(q.get(name).and_then(|v| v.as_str()), Some("1" | "true"));
    let filter = if flag("active") { "active" } else if flag("unclaimed") { "unclaimed" } else { "" };
    let res = match list_jobs(&state, filter) {
        Some(jobs) => Json(json!({ "jobs": jobs })).into_response(),
        None => (StatusCode::BAD_REQUEST, Json(json!({ "error": "active=1 or unclaimed=1 filter is required" }))).into_response(),
    };
    with_model_job_limit_header(res)
}

pub async fn get_model_job_route(
    State(state): State<Arc<AppState>>,
    remote: crate::httpx::MaybeConnectInfo,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, remote.0) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    if !is_valid_job_id(&id) {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response());
    }
    let res = match get_job(&state, &id) {
        Some(job) => Json(job).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response(),
    };
    with_model_job_limit_header(res)
}

pub async fn claim_model_job_route(
    State(state): State<Arc<AppState>>,
    remote: crate::httpx::MaybeConnectInfo,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, remote.0) {
        return resp;
    }
    let opts = CheckActiveSessionOpts { allow_expired: false, max_expired_age_ms: None, changes_data: false, allow_during_import: false, replaces_data: false };
    if let Err(fail) = check_active_session(&state, &headers, opts) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    if !is_valid_job_id(&id) {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response());
    }
    let (status, body) = claim_job(&state, &id);
    with_model_job_limit_header((status, Json(body)).into_response())
}

pub async fn delete_model_job_route(
    State(state): State<Arc<AppState>>,
    remote: crate::httpx::MaybeConnectInfo,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, remote.0) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    if !is_valid_job_id(&id) {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response());
    }
    let (status, body) = delete_job(&state, &id);
    with_model_job_limit_header((status, Json(body)).into_response())
}

pub async fn model_job_stream_route(
    State(state): State<Arc<AppState>>,
    remote: crate::httpx::MaybeConnectInfo,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, remote.0) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    if !is_valid_job_id(&id) {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response());
    }
    with_model_job_limit_header(stream_job(state.clone(), id).await)
}

pub async fn model_job_ws_route(
    State(state): State<Arc<AppState>>,
    remote: crate::httpx::MaybeConnectInfo,
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    query: axum::extract::RawQuery,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, remote.0) {
        return resp;
    }
    if !crate::proxy_stream::is_same_host_ws_request(&headers) {
        return with_model_job_limit_header((StatusCode::FORBIDDEN, Json(json!({ "error": "Forbidden origin" }))).into_response());
    }
    let auth = crate::httpx::query_param_of(&query, "risu-auth").unwrap_or_default();
    let mut auth_headers = headers.clone();
    if !auth.is_empty() && auth_header_value(&auth_headers).is_none() {
        match HeaderValue::from_str(&auth) {
            Ok(val) => {
                auth_headers.insert("risu-auth", val);
            }
            Err(_) => {
                return with_model_job_limit_header(
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": "Invalid Authorization Header" })),
                    )
                        .into_response(),
                );
            }
        }
    }
    if let Err(fail) = crate::auth::check_auth(&state, &auth_headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    if !is_valid_job_id(&id) {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response());
    }
    let offset = crate::httpx::query_param_of(&query, "offset")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v.floor() as u64).min(MODEL_JOB_MAX_JOURNAL_BYTES))
        .unwrap_or(0);
    if get_job(&state, &id).is_none() {
        return with_model_job_limit_header((StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response());
    }
    let state2 = state.clone();
    let job_id = id.clone();
    ws.max_message_size(64 * 1024)
        .max_frame_size(16 * 1024)
        .on_upgrade(move |socket| async move {
        stream_job_ws(state2, job_id, offset, socket).await
    })
}

fn auth_header_value(headers: &HeaderMap) -> Option<String> {
    headers.get("risu-auth").and_then(|v| v.to_str().ok()).map(str::to_string)
}

async fn ws_send(
    sink: &mut futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
    msg: axum::extract::ws::Message,
) -> Result<(), ()> {
    match tokio::time::timeout(std::time::Duration::from_millis(MODEL_JOB_WS_SEND_TIMEOUT_MS), sink.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

/// model-jobs.cjs heartbeat: a JSON `{"type":"ping"}` frame plus a control
/// Ping. Browsers swallow control frames without firing `onmessage`, so the
/// client's idle timer only resets on the text frame; without it a slow
/// first token killed healthy streams every 45s.
async fn send_keepalive(
    sink: &mut futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
) -> Result<(), ()> {
    ws_send(sink, axum::extract::ws::Message::Text(r#"{"type":"ping"}"#.into())).await?;
    ws_send(sink, axum::extract::ws::Message::Ping(bytes::Bytes::new())).await
}

async fn close_ws_cleanly(
    mut sink: futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
    mut stream: futures_util::stream::SplitStream<axum::extract::ws::WebSocket>,
) {
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        sink.send(axum::extract::ws::Message::Close(None)),
    )
    .await;
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), sink.close()).await;
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        while let Some(Ok(msg)) = stream.next().await {
            if matches!(msg, axum::extract::ws::Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

async fn stream_job_ws(state: Arc<AppState>, job_id: String, start_offset: u64, socket: axum::extract::ws::WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let mut job = match get_job(&state, &job_id) {
        Some(job) => job,
        None => {
            let _ = ws_send(&mut sink, axum::extract::ws::Message::Text(serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Job not found" })).unwrap().into())).await;
            close_ws_cleanly(sink, stream).await;
            return;
        }
    };
    let mut ping_tick = tokio::time::interval(std::time::Duration::from_secs(15));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_tick.tick().await;
    let mut awaiting_pong = false;
    while job.get("status").and_then(|v| v.as_str()) == Some("running") && job.get("upstreamStatus").is_none() {
        let handle = job_handle(&state, &job_id);
        let notified = handle.as_ref().map(|h| h.notify.notified());
        tokio::pin!(notified);
        if let Some(n) = notified.as_mut().as_pin_mut() {
            n.enable();
        }
        let next = get_job(&state, &job_id);
        match next {
            Some(next) => job = next,
            None => {
                let _ = ws_send(&mut sink, axum::extract::ws::Message::Text(serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Job not found" })).unwrap().into())).await;
                close_ws_cleanly(sink, stream).await;
                return;
            }
        }
        if job.get("status").and_then(|v| v.as_str()) != Some("running") || job.get("upstreamStatus").is_some() {
            break;
        }
        tokio::select! {
            _ = async {
                if let Some(n) = notified.as_pin_mut() {
                    tokio::select! {
                        _ = n => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                    }
                } else {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            } => {}
            _ = ping_tick.tick() => {
                if awaiting_pong || send_keepalive(&mut sink).await.is_err() {
                    return;
                }
                awaiting_pong = true;
            }
            msg = stream.next() => match msg {
                Some(Ok(axum::extract::ws::Message::Pong(_)))
                | Some(Ok(axum::extract::ws::Message::Ping(_))) => {
                    awaiting_pong = false;
                    continue;
                }
                Some(Ok(axum::extract::ws::Message::Close(frame))) => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        sink.send(axum::extract::ws::Message::Close(frame)),
                    )
                    .await;
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), sink.close()).await;
                    return;
                }
                None | Some(Err(_)) => return,
                _ => continue,
            }
        }
    }
    if ws_send(
        &mut sink,
        axum::extract::ws::Message::Text(
            serde_json::to_string(&json!({
                "type": "headers",
                "jobId": job.get("id"),
                "status": job.get("status"),
                "upstreamStatus": job.get("upstreamStatus"),
                "contentType": job.get("contentType").and_then(|v| v.as_str()).unwrap_or("application/octet-stream"),
            }))
            .unwrap()
            .into(),
        ),
    )
    .await
    .is_err()
    {
        return;
    }
    let Ok(path) = journal_path(&state, &job_id) else {
        let _ = ws_send(
            &mut sink,
            axum::extract::ws::Message::Text(
                serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Invalid job id" })).unwrap().into(),
            ),
        )
        .await;
        close_ws_cleanly(sink, stream).await;
        return;
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            let final_row = get_job(&state, &job_id);
            let status = match final_row.as_ref().and_then(|r| r.get("status")).and_then(|v| v.as_str()) {
                Some("aborted") => "aborted",
                _ => "failed",
            };
            let error = final_row
                .as_ref()
                .and_then(|r| r.get("error"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Journal open failed");
            let _ = ws_send(
                &mut sink,
                axum::extract::ws::Message::Text(
                    serde_json::to_string(&json!({
                        "type": "end",
                        "status": status,
                        "error": error,
                    }))
                    .unwrap()
                    .into(),
                ),
            )
            .await;
            close_ws_cleanly(sink, stream).await;
            return;
        }
    };
    if start_offset > 0 && file.seek(std::io::SeekFrom::Start(start_offset)).await.is_err() {
        let _ = ws_send(
            &mut sink,
            axum::extract::ws::Message::Text(
                serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Journal seek failed" })).unwrap().into(),
            ),
        )
        .await;
        close_ws_cleanly(sink, stream).await;
        return;
    }
    let mut saw_terminal = false;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let handle = job_handle(&state, &job_id);
        let notified = handle.as_ref().map(|h| h.notify.notified());
        tokio::pin!(notified);
        if let Some(n) = notified.as_mut().as_pin_mut() {
            n.enable();
        }
        match file.read(&mut buf).await {
            Ok(n) if n > 0 => {
                let bytes = bytes::Bytes::copy_from_slice(&buf[..n]);
                if ws_send(&mut sink, axum::extract::ws::Message::Binary(bytes)).await.is_err() {
                    return;
                }
            }
            Ok(_) => {
                if saw_terminal {
                    break;
                }
                if job_handle(&state, &job_id).is_none() {
                    saw_terminal = true;
                    continue;
                }
                let Some(n) = notified.as_pin_mut() else {
                    saw_terminal = true;
                    continue;
                };
                tokio::select! {
                    _ = tokio::time::timeout(std::time::Duration::from_millis(MODEL_JOB_TAIL_FALLBACK_MS), n) => {}
                    _ = ping_tick.tick() => {
                        if awaiting_pong || send_keepalive(&mut sink).await.is_err() {
                            return;
                        }
                        awaiting_pong = true;
                    }
                    msg = stream.next() => match msg {
                        Some(Ok(axum::extract::ws::Message::Pong(_)))
                        | Some(Ok(axum::extract::ws::Message::Ping(_))) => {
                            awaiting_pong = false;
                        }
                        Some(Ok(axum::extract::ws::Message::Close(frame))) => {
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_millis(500),
                                sink.send(axum::extract::ws::Message::Close(frame)),
                            )
                            .await;
                            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), sink.close()).await;
                            return;
                        }
                        None | Some(Err(_)) => return,
                        _ => {}
                    }
                }
            }
            Err(_) => break,
        }
    }
    let final_row = get_job(&state, &job_id);
    let status = final_row
        .as_ref()
        .and_then(|r| r.get("status"))
        .cloned()
        .unwrap_or_else(|| Value::String("done".into()));
    let error = final_row.as_ref().and_then(|r| r.get("error")).cloned();
    let _ = ws_send(
        &mut sink,
        axum::extract::ws::Message::Text(ws_end_payload(status, error).into()),
    )
    .await;
    close_ws_cleanly(sink, stream).await;
}

fn ws_end_payload(status: Value, error: Option<Value>) -> String {
    let mut payload = serde_json::Map::new();
    payload.insert("type".to_string(), Value::String("end".to_string()));
    payload.insert("status".to_string(), status);
    if let Some(error) = error.filter(|value| !value.is_null()) {
        payload.insert("error".to_string(), error);
    }
    Value::Object(payload).to_string()
}

// ── Pending sends ────────────────────────────────────────────────────────────

pub fn register_pending_send(state: &AppState, chat_id: &str, generation_id: Option<&str>) -> (StatusCode, Value) {
    if chat_id.is_empty() {
        return (StatusCode::BAD_REQUEST, json!({ "error": "chatId is required" }));
    }
    let chat_id = truncate_field(chat_id);
    let generation_id = generation_id.map(truncate_field);
    let conn = mj_conn(state);
    let _ = conn.execute(
        "INSERT INTO pending_sends (chat_id, generation_id, created_at) VALUES (?1, ?2, ?3) ON CONFLICT(chat_id) DO UPDATE SET generation_id = excluded.generation_id, created_at = excluded.created_at",
        params![chat_id, generation_id, now_ms() as i64],
    );
    let _ = conn.execute(
        "DELETE FROM pending_sends WHERE chat_id NOT IN (SELECT chat_id FROM pending_sends ORDER BY created_at DESC, rowid DESC LIMIT ?1)",
        params![PENDING_SEND_MAX_ENTRIES],
    );
    (StatusCode::OK, json!({ "success": true }))
}

pub fn list_pending_sends(state: &AppState) -> Vec<Value> {
    let conn = mj_conn(state);
    conn.prepare("SELECT chat_id, generation_id, created_at FROM pending_sends ORDER BY created_at ASC")
        .and_then(|mut s| s.query_map([], |r| Ok(json!({ "chatId": r.get::<_, String>(0)?, "generationId": r.get::<_, Option<String>>(1)?, "createdAt": r.get::<_, i64>(2)? })))
            .map(|rows| rows.filter_map(|r| r.ok()).collect()))
        .unwrap_or_default()
}

pub fn clear_pending_send(state: &AppState, chat_id: &str) -> Value {
    let chat_id = truncate_field(chat_id);
    let conn = mj_conn(state);
    let _ = conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1", params![chat_id]);
    json!({ "success": true })
}

pub fn clear_pending_send_generation(state: &AppState, chat_id: &str, generation_id: Option<&str>) -> Value {
    let chat_id = truncate_field(chat_id);
    let generation_id = generation_id.map(truncate_field);
    let conn = mj_conn(state);
    let changed = match generation_id {
        Some(gid) => conn
            .execute("DELETE FROM pending_sends WHERE chat_id = ?1 AND generation_id = ?2", params![chat_id, gid])
            .unwrap_or(0),
        None => conn
            .execute("DELETE FROM pending_sends WHERE chat_id = ?1 AND generation_id IS NULL", params![chat_id])
            .unwrap_or(0),
    };
    json!({ "cleared": changed > 0 })
}

/// `generation_id`: `None` claims any pending send for `chat_id`;
/// `Some(None)` matches only `generation_id IS NULL`; `Some(Some(gid))` matches exact `gid`.
pub fn claim_pending_send(state: &AppState, chat_id: &str, generation_id: Option<Option<&str>>) -> Value {
    let chat_id = truncate_field(chat_id);
    let conn = mj_conn(state);
    let changed = match generation_id {
        Some(Some(gid)) => conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1 AND generation_id = ?2", params![chat_id, truncate_field(gid)]).unwrap_or(0),
        Some(None) => conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1 AND generation_id IS NULL", params![chat_id]).unwrap_or(0),
        None => conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1", params![chat_id]).unwrap_or(0),
    };
    json!({ "claimed": changed > 0 })
}

/// Mirror server/node/model-jobs.cjs `pendingSendLimiter` (30 req / 30 s,
/// `skipSuccessfulRequests: true`, `validate: { xForwardedForHeader: false }`):
/// check before auth, refund on 2xx/3xx. The key is the peer address from
/// `ConnectInfo` only — a spoofed `x-forwarded-for`/`x-real-ip` must not buy
/// a fresh bucket.
fn pending_send_key(remote: Option<std::net::SocketAddr>) -> String {
    let ip = remote
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|| "local".into());
    format!("pending-sends:{ip}")
}

fn with_pending_send_limit(
    state: &AppState,
    remote: crate::httpx::MaybeConnectInfo,
    run: impl FnOnce() -> Response,
) -> Response {
    let key = pending_send_key(remote.0);
    let (allowed, _) = state.rate_limiters.hit(&key, PENDING_SEND_LIMIT, PENDING_SEND_WINDOW_MS);
    if !allowed {
        let mut res = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "Too many pending-send requests. Retry shortly." })),
        )
            .into_response();
        res.headers_mut().insert("ratelimit-limit", HeaderValue::from_static("30"));
        return res;
    }
    let mut res = run();
    if res.status().as_u16() < 400 {
        state.rate_limiters.refund(&key);
    }
    res.headers_mut().insert("ratelimit-limit", HeaderValue::from_static("30"));
    res
}

async fn with_pending_send_limit_async<F>(
    state: &AppState,
    remote: crate::httpx::MaybeConnectInfo,
    run: F,
) -> Response
where
    F: std::future::Future<Output = Response>,
{
    let key = pending_send_key(remote.0);
    let (allowed, _) = state.rate_limiters.hit(&key, PENDING_SEND_LIMIT, PENDING_SEND_WINDOW_MS);
    if !allowed {
        let mut res = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "Too many pending-send requests. Retry shortly." })),
        )
            .into_response();
        res.headers_mut().insert("ratelimit-limit", HeaderValue::from_static("30"));
        return res;
    }
    let mut res = run.await;
    if res.status().as_u16() < 400 {
        state.rate_limiters.refund(&key);
    }
    res.headers_mut().insert("ratelimit-limit", HeaderValue::from_static("30"));
    res
}

async fn read_pending_send_json(body: Body) -> Result<Value, Response> {
    let bytes = axum::body::to_bytes(body, 64 * 1024)
        .await
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "Request body too large" }))).into_response())?;
    serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid JSON body" }))).into_response())
}

pub async fn create_pending_send_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, body: Body) -> Response {
    with_pending_send_limit_async(&state, remote, async {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let body = match read_pending_send_json(body).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let (status, body) = register_pending_send(&state, body.get("chatId").and_then(|v| v.as_str()).unwrap_or(""), body.get("generationId").and_then(|v| v.as_str()));
        (status, Json(body)).into_response()
    })
    .await
}

pub async fn list_pending_sends_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo) -> Response {
    with_pending_send_limit(&state, remote, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        Json(json!({ "pendingSends": list_pending_sends(&state) })).into_response()
    })
}

pub async fn delete_pending_send_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, axum::extract::Path(chat_id): axum::extract::Path<String>) -> Response {
    with_pending_send_limit(&state, remote, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        Json(clear_pending_send(&state, &chat_id)).into_response()
    })
}

pub async fn delete_pending_send_generation_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, axum::extract::Path(chat_id): axum::extract::Path<String>, body: Body) -> Response {
    with_pending_send_limit_async(&state, remote, async {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let body = match read_pending_send_json(body).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let generation_id = match body.get("generationId") {
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            _ => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "generationId is required" }))).into_response(),
        };
        Json(clear_pending_send_generation(&state, &chat_id, generation_id)).into_response()
    })
    .await
}

pub async fn claim_pending_send_generation_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, axum::extract::Path(chat_id): axum::extract::Path<String>, body: Body) -> Response {
    with_pending_send_limit_async(&state, remote, async {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let body = match read_pending_send_json(body).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        let generation_id = match body.get("generationId") {
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.as_str())),
            _ => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "generationId is required" }))).into_response(),
        };
        Json(claim_pending_send(&state, &chat_id, generation_id)).into_response()
    })
    .await
}

pub async fn claim_pending_send_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, axum::extract::Path(chat_id): axum::extract::Path<String>) -> Response {
    with_pending_send_limit(&state, remote, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        Json(claim_pending_send(&state, &chat_id, None)).into_response()
    })
}

pub async fn cleanup_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(model_job_cleanup_interval_ms()));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tick.tick().await;
        let state_ref = state.clone();
        let _ = tokio::task::spawn_blocking(move || cleanup_terminal_jobs(&state_ref)).await;
    }
}

pub fn init(state: &AppState) {
    {
        let conn = mj_conn(state);
        open_schema_conn(&conn);
    }
    crate::db::ensure_private_sqlite_files(&state.save_dir.join("model-jobs.db"));
    mark_running_jobs_failed(state, "server restart");
    cleanup_terminal_jobs(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy_stream::{
        canonical_origin_from_url, extract_configured_local_origins, is_always_blocked_metadata_or_link_local_host,
        is_local_hostname, is_private_or_loopback_ip,
    };

    #[test]
    fn ssrf_classifies_hosts_and_addresses() {
        // Cloud metadata and link-local ranges are refused whoever asks.
        for host in [
            "169.254.169.254",
            "100.100.100.200",
            "metadata.google.internal",
            "eu.metadata.google.internal",
            "metadata.goog",
            "instance-data",
            "instance-data.ec2.internal",
            "FE80::1",
            "fd00:ec2::254",
            "::ffff:169.254.170.2",
        ] {
            assert!(is_always_blocked_metadata_or_link_local_host(host), "{host} must always be blocked");
        }
        assert!(!is_always_blocked_metadata_or_link_local_host("api.openai.com"));
        assert!(!is_always_blocked_metadata_or_link_local_host("8.8.8.8"));
        // Private, loopback and single-label targets need Local Network Mode.
        for ip in [
            "127.0.0.1",
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "172.16.0.1",
            "192.168.1.5",
            "198.18.0.1",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fec0::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "64:ff9b::127.0.0.1",
            "2002:7f00:1::",
        ] {
            let parsed: std::net::IpAddr = ip.parse().expect("valid ip literal");
            assert!(is_private_or_loopback_ip(parsed), "{ip} must read as local");
        }
        for ip in ["8.8.8.8", "2001:4860:4860::8888", "140.82.113.3"] {
            let parsed: std::net::IpAddr = ip.parse().expect("valid ip literal");
            assert!(!is_private_or_loopback_ip(parsed), "{ip} is public");
        }
        for name in ["localhost", "ollama", "ollama.local", "ollama.", ""] {
            assert!(is_local_hostname(name), "{name} is a local name");
        }
        assert!(!is_local_hostname("api.openai.com"));
        // A trailing dot must not smuggle a name past the single-label rule.
        assert!(is_local_hostname("localhost."));
    }

    #[test]
    fn canonical_origin_includes_only_non_default_ports() {
        let origin = |raw| canonical_origin_from_url(&url::Url::parse(raw).unwrap());
        assert_eq!(origin("http://127.0.0.1:11434/api/generate").as_deref(), Some("http://127.0.0.1:11434"));
        assert_eq!(origin("http://127.0.0.1/api").as_deref(), Some("http://127.0.0.1:80"));
        assert_eq!(origin("https://api.openai.com/v1").as_deref(), Some("https://api.openai.com:443"));
        // The url crate strips a trailing dot; the host then still reads as
        // loopback or a local name, so nothing reaches the allowlist by it.
        assert_eq!(origin("http://127.0.0.1.:11434/api").as_deref(), Some("http://127.0.0.1:11434"));
        assert_eq!(origin("ftp://127.0.0.1:21").as_deref(), None);
    }

    fn db_value_for_origins(value: &Value) -> Value {
        let dir = std::env::temp_dir().join(format!("prust-jobs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open_db(&dir).unwrap();
        let bytes = crate::risu_save::encode_risu_save_legacy(value);
        db.kv_set(crate::db::DB_BLOB_KEY, &bytes).unwrap();
        let raw = db.kv_get(crate::db::DB_BLOB_KEY).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        crate::risu_save::decode_risu_save(&raw).unwrap()
    }

    #[test]
    fn only_configured_endpoints_may_be_private() {
        let doc = db_value_for_origins(&json!({
            "characters": [],
            "localNetworkMode": true,
            "ollamaURL": "http://localhost:11434/v1",
            "customModels": [{ "url": "http://192.168.1.20:5000/v1/chat" }],
            "modelPresets": [{
                "profileSnapshot": { "endpoint": { "url": "https://model.example.test/v1" }, "schema": [
                    { "key": "customEndpoint", "mapsTo": { "target": "custom", "path": "endpointUrl" } }
                ] },
                "userValues": { "customEndpoint": "http://10.0.0.9:8080/v1" }
            }],
            "botPresets": [{ "koboldURL": "http://127.0.0.1:5001/v2/generate" }],
            "forceReplaceUrl": "http://metadata.goog/latest/meta-data"
        }));
        let origins = extract_configured_local_origins(&doc, 0);
        for expected in [
            "http://localhost:11434",
            "http://192.168.1.20:5000",
            "https://model.example.test:443",
            "http://10.0.0.9:8080",
            "http://127.0.0.1:5001",
        ] {
            assert!(origins.contains(expected), "missing {expected} in {origins:?}");
        }
        // Metadata stays out of the allowlist even when the user typed it in.
        assert!(!origins.iter().any(|o| o.contains("metadata.goog")));
        // Without Local Network Mode nothing private is trusted.
        let off = db_value_for_origins(&json!({ "characters": [], "ollamaURL": "http://localhost:11434/v1" }));
        assert!(extract_configured_local_origins(&off, 0).is_empty());
    }

    #[test]
    fn upstream_headers_lowercase_and_strip() {
        let headers = json!({ "Risu-Auth": "x", "Accept": "text/event-stream", "content-type": "json" });
        let out = normalize_upstream_headers(&headers);
        assert!(out.iter().any(|(k, v)| k == "accept" && v == "text/event-stream"));
        assert!(!out.iter().any(|(k, _)| k == "risu-auth"));
        assert!(out.iter().any(|(k, v)| k == "accept-encoding" && v == "identity"));
    }

    #[test]
    fn timeout_defaults() {
        assert_eq!(normalize_timeout_ms(None), MODEL_JOB_DEFAULT_TIMEOUT_MS);
        assert_eq!(normalize_timeout_ms(Some(1e12)), MODEL_JOB_MAX_TIMEOUT_MS);
        assert_eq!(normalize_timeout_ms(Some(0.5)), 1);
    }

    #[test]
    fn pending_send_limiter_skips_success_and_caps_failures() {
        let dir = std::env::temp_dir().join(format!("prust-mj-rl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let state = AppState::new(db, dir.clone(), None);
        for _ in 0..35 {
            let res = with_pending_send_limit(&state, crate::httpx::MaybeConnectInfo(None), || StatusCode::OK.into_response());
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(res.headers().get("ratelimit-limit").unwrap(), "30");
        }
        for _ in 0..30 {
            let res = with_pending_send_limit(&state, crate::httpx::MaybeConnectInfo(None), || StatusCode::BAD_REQUEST.into_response());
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        let blocked = with_pending_send_limit(&state, crate::httpx::MaybeConnectInfo(None), || StatusCode::BAD_REQUEST.into_response());
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        // Null generationId must not claim a non-null generation row (matches model-jobs.cjs).
        let (st, _) = register_pending_send(&state, "chat-x", Some("gen-1"));
        assert_eq!(st, StatusCode::OK);
        assert_eq!(claim_pending_send(&state, "chat-x", Some(None)), json!({ "claimed": false }));
        assert_eq!(claim_pending_send(&state, "chat-x", Some(Some("gen-1"))), json!({ "claimed": true }));
        assert_eq!(claim_pending_send(&state, "chat-x", Some(Some("gen-1"))), json!({ "claimed": false }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// model-jobs.cjs pendingSendLimiter validates `xForwardedForHeader:
    /// false`: the bucket follows the peer address, never a spoofed header.
    #[test]
    fn pending_send_limiter_keys_by_peer_address_not_forged_headers() {
        use std::net::SocketAddr;
        let remote = crate::httpx::MaybeConnectInfo("203.0.113.7:5555".parse::<SocketAddr>().ok());
        assert_eq!(pending_send_key(remote.0), "pending-sends:203.0.113.7");
        // No ConnectInfo (e.g. a service-level oneshot) is "local", and a
        // spoofed x-forwarded-for/x-real-ip changes nothing.
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "198.51.100.1, 10.0.0.1".parse().unwrap());
        headers.insert("x-real-ip", "198.51.100.2".parse().unwrap());
        assert_eq!(pending_send_key(None), "pending-sends:local");

        let dir = std::env::temp_dir().join(format!("prust-mj-ip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let state = AppState::new(db, dir.clone(), None);
        // A single remote saturating its own bucket must not block another.
        let other = crate::httpx::MaybeConnectInfo("203.0.113.8:1".parse::<SocketAddr>().ok());
        for _ in 0..30 {
            let res = with_pending_send_limit(&state, remote, || StatusCode::BAD_REQUEST.into_response());
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        let blocked = with_pending_send_limit(&state, remote, || StatusCode::BAD_REQUEST.into_response());
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        let free = with_pending_send_limit(&state, other, || StatusCode::BAD_REQUEST.into_response());
        assert_eq!(free.status(), StatusCode::BAD_REQUEST);
        let local = with_pending_send_limit(&state, crate::httpx::MaybeConnectInfo(None), || StatusCode::BAD_REQUEST.into_response());
        assert_eq!(local.status(), StatusCode::BAD_REQUEST, "forged XFF must not open the remote's bucket");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws_end_payload_omits_missing_or_null_error() {
        let without_error: Value = serde_json::from_str(&ws_end_payload(Value::String("done".into()), None)).unwrap();
        assert_eq!(without_error, json!({ "type": "end", "status": "done" }));
        assert!(without_error.get("error").is_none());

        let null_error: Value = serde_json::from_str(&ws_end_payload(Value::String("done".into()), Some(Value::Null))).unwrap();
        assert_eq!(null_error, json!({ "type": "end", "status": "done" }));
        assert!(null_error.get("error").is_none());

        let with_error: Value = serde_json::from_str(&ws_end_payload(
            Value::String("failed".into()),
            Some(Value::String("upstream timeout".into())),
        ))
        .unwrap();
        assert_eq!(with_error, json!({ "type": "end", "status": "failed", "error": "upstream timeout" }));
    }

    #[test]
    fn cleanup_sweeps_orphan_journals() {
        let dir = std::env::temp_dir().join(format!("prust-mj-orphan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let state = AppState::new(db, dir.clone(), None);
        let orphan = journal_path(&state, "orphan-id").unwrap();
        std::fs::write(&orphan, b"orphan").unwrap();
        assert!(orphan.exists());
        cleanup_terminal_jobs(&state);
        assert!(!orphan.exists(), "cleanup_terminal_jobs must sweep orphan journals");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn migrates_legacy_schema_and_persists_post_processing_flags() {
        let dir = std::env::temp_dir().join(format!("prust-mj-flags-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Seed a legacy model-jobs.db missing decoupled_streaming and escape_output.
        {
            let conn = rusqlite::Connection::open(dir.join("model-jobs.db")).unwrap();
            conn.execute(
                "CREATE TABLE model_jobs (
                    id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, character_id TEXT, generation_id TEXT,
                    adapter_kind TEXT, model TEXT, model_label TEXT, target_origin TEXT,
                    kind TEXT NOT NULL DEFAULT 'main', streaming INTEGER NOT NULL DEFAULT 0,
                    input_tokens INTEGER, output_tokens INTEGER, max_context INTEGER,
                    status TEXT NOT NULL, upstream_status INTEGER, content_type TEXT, error TEXT,
                    created_at INTEGER NOT NULL, ended_at INTEGER, bytes INTEGER NOT NULL DEFAULT 0,
                    claimed INTEGER NOT NULL DEFAULT 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO model_jobs (id, chat_id, kind, streaming, status, created_at)
                 VALUES ('legacy-job', 'chat-legacy', 'main', 1, 'done', 1000)",
                [],
            )
            .unwrap();
        }

        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let target_url = "http://127.0.0.1:9/v1/chat";
        let doc = json!({
            "localNetworkMode": true,
            "forceReplaceUrl": target_url,
            "characters": []
        });
        db.kv_set("database/database.bin", &crate::risu_save::encode_risu_save_legacy(&doc)).unwrap();
        let state = Arc::new(AppState::new(db, dir.clone(), None));
        let legacy = get_job(&state, "legacy-job").expect("legacy job must migrate cleanly");
        assert_eq!(legacy["decoupledStreaming"], json!(false));
        assert_eq!(legacy["escapeOutput"], json!(false));

        let res = create_job(
            &state,
            &CreateJobArgs {
                target_url,
                method: "POST",
                headers: json!({}),
                body: Some("{}"),
                chat_id: "chat-flags",
                character_id: None,
                generation_id: Some("gen-flags"),
                adapter_kind: Some("openai-compatible"),
                model: None,
                model_label: None,
                input_tokens: None,
                output_tokens: None,
                max_context: None,
                kind: "main",
                streaming: true,
                decoupled_streaming: true,
                escape_output: true,
                timeout_ms: None,
            },
        )
        .await;
        assert_eq!(res.status, StatusCode::OK, "{}", res.body);
        let job_id = res.job_id.unwrap();
        let job = get_job(&state, &job_id).unwrap();
        assert_eq!(job["streaming"], json!(true));
        assert_eq!(job["decoupledStreaming"], json!(true));
        assert_eq!(job["escapeOutput"], json!(true));
        let listed = list_jobs(&state, "active").unwrap();
        let listed_job = listed.iter().find(|j| j["id"] == job_id).expect("active list must include job");
        assert_eq!(listed_job["decoupledStreaming"], json!(true));
        assert_eq!(listed_job["escapeOutput"], json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_schema_conn_migrates_minimal_legacy_table() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE model_jobs (
                id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, generation_id TEXT,
                adapter_kind TEXT, kind TEXT NOT NULL DEFAULT 'main', streaming INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL, upstream_status INTEGER, content_type TEXT, error TEXT,
                created_at INTEGER NOT NULL, ended_at INTEGER, bytes INTEGER NOT NULL DEFAULT 0,
                claimed INTEGER NOT NULL DEFAULT 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO model_jobs (id, chat_id, status, created_at) VALUES ('old-1', 'chat-old', 'done', 1000)",
            [],
        )
        .unwrap();

        open_schema_conn(&conn);

        conn.query_row(
            "SELECT character_id, model, model_label, target_origin, input_tokens, output_tokens, max_context, decoupled_streaming, escape_output FROM model_jobs WHERE id = 'old-1'",
            [],
            |r| {
                assert!(r.get::<_, Option<String>>(0)?.is_none());
                assert!(r.get::<_, Option<String>>(1)?.is_none());
                assert!(r.get::<_, Option<String>>(2)?.is_none());
                assert!(r.get::<_, Option<String>>(3)?.is_none());
                assert!(r.get::<_, Option<i64>>(4)?.is_none());
                assert!(r.get::<_, Option<i64>>(5)?.is_none());
                assert!(r.get::<_, Option<i64>>(6)?.is_none());
                assert_eq!(r.get::<_, i64>(7)?, 0);
                assert_eq!(r.get::<_, i64>(8)?, 0);
                Ok(())
            },
        )
        .unwrap();
    }
}