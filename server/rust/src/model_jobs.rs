//! Model jobs (model-jobs.cjs): durable server-side recorder relay. The
//! server fetches the provider, streams bytes to the client unchanged and
//! appends them to `save/model-jobs/<id>.journal`; clients recover via HTTP
//! or WS replay. Pending-sends tombstones live beside the jobs table.

use crate::proxy_stream::{
    canonical_origin_from_url, get_trusted_local_network_origins, is_blocked_proxy_metadata_host,
    is_local_hostname, is_private_or_loopback_ip, is_self_server_target_url,
    normalize_forward_headers, parse_ip_literal, send_safe_upstream_request,
    validate_outbound_target_url, SafeUpstreamError, SafeUpstreamRequest, ValidatedOutboundTarget,
};
use crate::state::{now_ms, AppState, ModelJobHandle};
use axum::{
    body::Body,
    extract::{State, WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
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

pub const MODEL_JOB_DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub const MODEL_JOB_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const MODEL_JOB_MAX_JOURNAL_BYTES: u64 = 256 * 1024 * 1024;
pub const MODEL_JOB_TAIL_FALLBACK_MS: u64 = 1000;
pub const MODEL_JOB_CLEANUP_INTERVAL_MS: u64 = 10 * 60 * 1000;
pub const MODEL_JOB_MAX_RETAINED_TERMINAL: i64 = 50;
pub const MODEL_JOB_MAX_RETAINED_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const PENDING_SEND_MAX_AGE_MS: u64 = 48 * 60 * 60 * 1000;
const PENDING_SEND_LIMIT: u32 = 30;
const PENDING_SEND_WINDOW_MS: u64 = 30_000;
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

pub fn open_schema(db: &crate::db::Db) {
    let conn = db.conn();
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
    let conn = state.db.conn();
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
    let conn = state.db.conn();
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
    let conn = state.db.conn();
    let _ = conn.execute("UPDATE model_jobs SET status = 'failed', error = ?1, ended_at = ?2 WHERE status = 'running'", params![reason, now_ms() as i64]);
}

pub fn cleanup_terminal_jobs(state: &AppState) {
    let conn = state.db.conn();
    let expired: Vec<String> = conn
        .prepare("SELECT id FROM model_jobs WHERE status IN ('done','failed','aborted') AND (claimed = 1 OR kind = 'aux' OR status = 'aborted') AND ended_at < ?1")
        .and_then(|mut s| s.query_map(params![now_ms() as i64 - MODEL_JOB_MAX_RETAINED_AGE_MS as i64], |r| r.get(0)).map(|rows| rows.filter_map(|r| r.ok()).collect()))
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
    let _ = conn.execute("DELETE FROM pending_sends WHERE created_at < ?1", params![now_ms() as i64 - PENDING_SEND_MAX_AGE_MS as i64]);
}

fn is_blocked_job_target(state: &AppState, parsed: &url::Url) -> bool {
    let host = parsed.host_str().unwrap_or("");
    if is_blocked_proxy_metadata_host(host) {
        return true;
    }
    let own_port = state.port.load(Ordering::Relaxed);
    if is_self_server_target_url(own_port, parsed) {
        return true;
    }
    let allowed_origins = get_trusted_local_network_origins(state);
    let allow_private = canonical_origin_from_url(parsed, false)
        .as_ref()
        .is_some_and(|origin| allowed_origins.contains(origin));
    if let Some(ip) = parse_ip_literal(host) {
        return !allow_private && is_private_or_loopback_ip(ip);
    }
    !allow_private && is_local_hostname(host)
}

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
}

pub fn create_job(state: &AppState, args: &CreateJobArgs) -> CreateJobResult {
    let fail = |status, body| CreateJobResult { status, body, job_id: None };
    if args.chat_id.is_empty() {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": "chatId is required" }));
    }
    let target_url = args.target_url.trim();
    let Ok(parsed) = url::Url::parse(target_url) else {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": "Invalid target URL" }));
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": "Invalid target URL" }));
    }
    if is_blocked_job_target(state, &parsed) {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": "Invalid target URL" }));
    }
    let method = args.method.to_uppercase();
    if method != "POST" {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": "Invalid method" }));
    }
    let kind = if args.kind == "aux" { "aux" } else { "main" };
    let character_id = args.character_id.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.chars().take(128).collect::<String>());
    let conn = state.db.conn();
    if kind == "main" {
        let running: Option<(String, Option<String>)> = conn
            .query_row("SELECT id, generation_id FROM model_jobs WHERE chat_id = ?1 AND status = 'running' AND kind = 'main' LIMIT 1", params![args.chat_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        if let Some((job_id, generation_id)) = running {
            return fail(
                StatusCode::CONFLICT,
                json!({ "error": "A job is already running for this chat", "reason": "chat", "jobId": job_id, "chatId": args.chat_id, "generationId": generation_id }),
            );
        }
        if let Some(character_id) = &character_id {
            let running: Option<(String, String, Option<String>)> = conn
                .query_row("SELECT id, chat_id, generation_id FROM model_jobs WHERE character_id = ?1 AND status = 'running' AND kind = 'main' LIMIT 1", params![character_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .ok();
            if let Some((job_id, chat_id, generation_id)) = running {
                return fail(
                    StatusCode::CONFLICT,
                    json!({ "error": "A job is already running for this character", "reason": "character", "jobId": job_id, "chatId": chat_id, "generationId": generation_id }),
                );
            }
        }
    }
    let job_id = uuid::Uuid::new_v4().to_string();
    let trunc = |v: Option<&str>| v.map(|v| v.chars().take(128).collect::<String>());
    let round = |v: Option<f64>| v.map(|v| (v.max(0.0)).round() as i64);
    let _ = conn.execute(
        "INSERT INTO model_jobs (id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, decoupled_streaming, escape_output, input_tokens, output_tokens, max_context, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'running', ?16)",
        params![
            job_id,
            args.chat_id,
            character_id,
            args.generation_id,
            args.adapter_kind,
            trunc(args.model),
            trunc(args.model_label),
            format!("{}{}", parsed.origin().ascii_serialization(), parsed.path()),
            kind,
            if args.streaming { 1 } else { 0 },
            if args.decoupled_streaming { 1 } else { 0 },
            if args.escape_output { 1 } else { 0 },
            round(args.input_tokens),
            round(args.output_tokens),
            round(args.max_context),
            now_ms() as i64,
        ],
    );
    drop(conn);
    // Touch the journal synchronously so readers never race the async open.
    if let Ok(path) = journal_path(state, &job_id) {
        let _ = std::fs::write(path, []);
    }
    let handle = Arc::new(ModelJobHandle {
        status: std::sync::atomic::AtomicU8::new(0),
        size: std::sync::atomic::AtomicU64::new(0),
        abort: std::sync::Mutex::new(None),
        updated_at: std::sync::atomic::AtomicU64::new(now_ms()),
        notify: Arc::new(tokio::sync::Notify::new()),
    });
    state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).insert(job_id.clone(), handle.clone());
    CreateJobResult { status: StatusCode::OK, body: json!({ "jobId": job_id }), job_id: Some(job_id) }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_run_job(
    state: Arc<AppState>,
    handle: Arc<ModelJobHandle>,
    job_id: String,
    target: ValidatedOutboundTarget,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout_ms: u64,
    allow_private_origins: std::collections::HashSet<String>,
    exclude_port: u16,
) {
    let state = state.clone();
    let handle2 = handle.clone();
    let abort_token = tokio_util::sync::CancellationToken::new();
    let token2 = abort_token.clone();
    let task = tokio::spawn(async move {
        run_job(
            &state,
            &handle2,
            &job_id,
            target,
            method,
            headers,
            body,
            timeout_ms,
            allow_private_origins,
            exclude_port,
            token2,
        )
        .await;
    });
    let mut slot = handle.abort.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(task.abort_handle());
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    state: &AppState,
    handle: &ModelJobHandle,
    job_id: &str,
    target: ValidatedOutboundTarget,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout_ms: u64,
    allow_private_origins: std::collections::HashSet<String>,
    exclude_port: u16,
    abort: tokio_util::sync::CancellationToken,
) {
    let Ok(path) = journal_path(state, job_id) else {
        finalize(state, job_id, "failed", Some("Invalid model job id".into()), handle);
        return;
    };
    let parsed_method = Method::from_bytes(method.as_bytes()).unwrap_or(Method::POST);
    let resp = send_safe_upstream_request(
        state,
        SafeUpstreamRequest {
            target,
            method: parsed_method,
            headers,
            body: body.map(bytes::Bytes::from),
            timeout: std::time::Duration::from_millis(timeout_ms),
            max_redirects: 0,
            reject_redirects: false,
            allow_private_origins: Some(&allow_private_origins),
            exclude_port,
        },
    )
    .await;
    let resp = match resp {
        Ok(resp) => resp,
        Err(SafeUpstreamError::Ssrf(err)) => {
            finalize(state, job_id, "failed", Some(err.message), handle);
            abort.cancel();
            return;
        }
        Err(SafeUpstreamError::Request(_)) => {
            finalize(state, job_id, "failed", Some("Upstream request failed".into()), handle);
            abort.cancel();
            return;
        }
    };
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(str::to_string);
    {
        let conn = state.db.conn();
        let _ = conn.execute(
            "UPDATE model_jobs SET upstream_status = ?1, content_type = ?2 WHERE id = ?3",
            params![resp.status().as_u16() as i64, content_type, job_id],
        );
    }
    handle.updated_at.store(now_ms(), Ordering::Relaxed);
    handle.notify.notify_waiters();
    let mut file = match tokio::fs::OpenOptions::new().append(true).create(true).open(&path).await {
        Ok(file) => file,
        Err(_) => {
            finalize(state, job_id, "failed", Some("Journal open failed".into()), handle);
            return;
        }
    };
    let mut stream = resp.bytes_stream();
    let mut error: Option<String> = None;
    loop {
        tokio::select! {
            chunk = stream.next() => match chunk {
                Some(Ok(bytes)) if !bytes.is_empty() => {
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
                Some(Ok(_)) => {}
                Some(Err(err)) => {
                    error = Some(format!("{err}"));
                    break;
                }
                None => break,
            },
            _ = abort.cancelled() => {
                let _ = file.flush().await;
                finalize(state, job_id, "aborted", None, handle);
                return;
            }
        }
    }
    let _ = file.flush().await;
    let size = handle.size.load(Ordering::Relaxed);
    let status = if error.is_none() { "done" } else if abort.is_cancelled() { "aborted" } else { "failed" };
    finalize(state, job_id, status, error, handle);
    let _ = size;
}

fn finalize(state: &AppState, job_id: &str, status: &str, error: Option<String>, handle: &ModelJobHandle) {
    let conn = state.db.conn();
    let _ = conn.execute(
        "UPDATE model_jobs SET status = ?1, error = ?2, ended_at = ?3, bytes = ?4 WHERE id = ?5",
        params![status, error, now_ms() as i64, handle.size.load(Ordering::Relaxed) as i64, job_id],
    );
    handle.status.store(if status == "done" { 1 } else { 2 }, Ordering::Relaxed);
    handle.updated_at.store(now_ms(), Ordering::Relaxed);
    handle.notify.notify_waiters();
    state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).remove(job_id);
}

pub fn claim_job(state: &AppState, job_id: &str) -> (StatusCode, Value) {
    if !is_valid_job_id(job_id) {
        return (StatusCode::BAD_REQUEST, json!({ "error": "Invalid job id" }));
    }
    let conn = state.db.conn();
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
    let conn = state.db.conn();
    let running: Option<(String, String)> = conn
        .query_row("SELECT id, status FROM model_jobs WHERE id = ?1", params![job_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok();
    let Some((row_id, status)) = running else {
        return (StatusCode::NOT_FOUND, json!({ "error": "Job not found" }));
    };
    let handle = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).get(&row_id).cloned();
    let active = handle;
    if let Some(handle) = active {
        if let Some(abort) = handle.abort.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            abort.abort();
        }
        handle.notify.notify_waiters();
        return (StatusCode::OK, json!({ "success": true, "aborted": status == "running" }));
    }
    let _ = conn.execute("DELETE FROM model_jobs WHERE id = ?1", params![row_id]);
    if let Ok(path) = journal_path(state, &row_id) {
        let _ = std::fs::remove_file(path);
    }
    (StatusCode::OK, json!({ "success": true, "deleted": true }))
}

async fn wait_for_job_event(state: &AppState, job_id: &str, timeout_ms: u64) {
    let handle = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).get(job_id).cloned();
    let Some(handle) = handle else { return };
    tokio::select! {
        _ = handle.notify.notified() => {}
        _ = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)) => {}
    }
}

fn job_headers(_state: &AppState, job: &Value, extra_status: Option<i64>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let content_type = job.get("contentType").and_then(|v| v.as_str()).unwrap_or("application/octet-stream");
    headers.insert("content-type", HeaderValue::from_str(content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")));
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
        wait_for_job_event(&state, &job_id, 25).await;
        let next = get_job(&state, &job_id);
        match next {
            Some(next) => job = next,
            None => return (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response(),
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
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let Ok(path) = journal_path(&state, &job_id) else {
            return;
        };
        let mut offset = 0u64;
        let mut saw_terminal = false;
        loop {
            let chunk: Option<bytes::Bytes> = {
                let Ok(mut file) = tokio::fs::File::open(&path).await else { break };
                if file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
                    offset = 0;
                }
                let mut buf = vec![0u8; 64 * 1024];
                match file.read_buf(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        offset += n as u64;
                        Some(bytes::Bytes::from(buf[..n].to_vec()))
                    }
                    Err(_) => None,
                }
            };
            match chunk {
                Some(chunk) => {
                    if tx.send(chunk).is_err() {
                        break;
                    }
                    wait_for_job_event(&state, &job_id, 25).await;
                }
                None => {
                    if saw_terminal {
                        break;
                    }
                    if !state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&job_id) {
                        saw_terminal = true;
                        continue;
                    }
                    wait_for_job_event(&state, &job_id, MODEL_JOB_TAIL_FALLBACK_MS).await;
                }
            }
        }
    });
    tokio_stream::wrappers::UnboundedReceiverStream::new(rx)
}

// ── Routes ───────────────────────────────────────────────────────────────────

pub async fn create_model_job_route(
    State(state): State<Arc<AppState>>,
    crate::routes::OptionalPeerAddr(peer): crate::routes::OptionalPeerAddr,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, peer) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    let body = body.0;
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
    if args.chat_id.is_empty() {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "chatId is required" }))).into_response());
    }
    if args.method.to_uppercase() != "POST" {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid method" }))).into_response());
    }
    let allow_private = get_trusted_local_network_origins(&state);
    let exclude_port = state.port.load(Ordering::Relaxed);
    let validated = match validate_outbound_target_url(
        args.target_url,
        Some(&allow_private),
        exclude_port,
        StatusCode::BAD_REQUEST,
        "Disallowed target URL",
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return with_model_job_limit_header((err.status, Json(json!({ "error": err.message }))).into_response()),
    };
    let result = create_job(&state, &args);
    if let Some(job_id) = result.job_id.clone() {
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
                allow_private,
                exclude_port,
            );
        }
    }
    with_model_job_limit_header((result.status, Json(result.body)).into_response())
}

pub async fn list_model_jobs_route(
    State(state): State<Arc<AppState>>,
    crate::routes::OptionalPeerAddr(peer): crate::routes::OptionalPeerAddr,
    headers: HeaderMap,
    query: axum::extract::RawQuery,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, peer) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    let q = crate::httpx::query_json(&query);
    let filter = if q.get("active").is_some() { "active" } else if q.get("unclaimed").is_some() { "unclaimed" } else { "" };
    let res = match list_jobs(&state, filter) {
        Some(jobs) => Json(json!({ "jobs": jobs })).into_response(),
        None => (StatusCode::BAD_REQUEST, Json(json!({ "error": "active=1 or unclaimed=1 filter is required" }))).into_response(),
    };
    with_model_job_limit_header(res)
}

pub async fn get_model_job_route(
    State(state): State<Arc<AppState>>,
    crate::routes::OptionalPeerAddr(peer): crate::routes::OptionalPeerAddr,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, peer) {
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
    crate::routes::OptionalPeerAddr(peer): crate::routes::OptionalPeerAddr,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, peer) {
        return resp;
    }
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    let opts = crate::auth::CheckActiveSessionOpts {
        allow_expired: false,
        max_expired_age_ms: None,
        changes_data: false,
        allow_during_import: false,
        replaces_data: false,
    };
    if let Err(fail) = crate::auth::check_active_session(&state, &headers, opts) {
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
    crate::routes::OptionalPeerAddr(peer): crate::routes::OptionalPeerAddr,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, peer) {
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
    crate::routes::OptionalPeerAddr(peer): crate::routes::OptionalPeerAddr,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, peer) {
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
    crate::routes::OptionalPeerAddr(peer): crate::routes::OptionalPeerAddr,
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    query: axum::extract::RawQuery,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if let Some(resp) = check_model_job_limit(&state, peer) {
        return resp;
    }
    if !crate::proxy_stream::is_same_host_ws_request(&headers) {
        return with_model_job_limit_header((StatusCode::FORBIDDEN, Json(json!({ "error": "Forbidden origin" }))).into_response());
    }
    let auth = crate::httpx::query_param_of(&query, "risu-auth").unwrap_or_default();
    let mut auth_headers = headers.clone();
    if !auth.is_empty() && auth_header_value(&auth_headers).is_none() {
        if let Ok(val) = HeaderValue::from_str(&auth) {
            auth_headers.insert("risu-auth", val);
        }
    }
    if let Err(fail) = crate::auth::check_auth(&state, &auth_headers, false) {
        return with_model_job_limit_header((fail.status, Json(fail.body)).into_response());
    }
    if !is_valid_job_id(&id) {
        return with_model_job_limit_header((StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid job id" }))).into_response());
    }
    let offset = crate::httpx::query_param_of(&query, "offset").and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0).map(|v| v.floor() as u64).unwrap_or(0);
    if get_job(&state, &id).is_none() {
        return with_model_job_limit_header((StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response());
    }
    let state2 = state.clone();
    let job_id = id.clone();
    ws.on_upgrade(move |socket| async move {
        stream_job_ws(state2, job_id, offset, socket).await
    })
}

fn auth_header_value(headers: &HeaderMap) -> Option<String> {
    headers.get("risu-auth").and_then(|v| v.to_str().ok()).map(str::to_string)
}

async fn stream_job_ws(state: Arc<AppState>, job_id: String, start_offset: u64, socket: axum::extract::ws::WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let mut job = match get_job(&state, &job_id) {
        Some(job) => job,
        None => {
            let _ = sink.send(axum::extract::ws::Message::Text(serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Job not found" })).unwrap().into())).await;
            return;
        }
    };
    while job.get("status").and_then(|v| v.as_str()) == Some("running") && job.get("upstreamStatus").is_none() {
        wait_for_job_event(&state, &job_id, 25).await;
        let next = get_job(&state, &job_id);
        match next {
            Some(next) => job = next,
            None => {
                let _ = sink.send(axum::extract::ws::Message::Text(serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Job not found" })).unwrap().into())).await;
                return;
            }
        }
    }
    let _ = sink
        .send(axum::extract::ws::Message::Text(
            serde_json::to_string(&json!({
                "type": "headers",
                "jobId": job.get("id"),
                "status": job.get("status"),
                "upstreamStatus": job.get("upstreamStatus"),
                "contentType": job.get("contentType").and_then(|v| v.as_str()).unwrap_or("application/octet-stream"),
            }))
            .unwrap()
            .into(),
        ))
        .await;
    let Ok(path) = journal_path(&state, &job_id) else {
        let _ = sink
            .send(axum::extract::ws::Message::Text(
                serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Invalid job id" }))
                    .unwrap()
                    .into(),
            ))
            .await;
        return;
    };
    let mut offset = start_offset;
    let mut saw_terminal = false;
    loop {
        let chunk = {
            let Ok(mut file) = tokio::fs::File::open(&path).await else { break };
            if file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
                offset = 0;
            }
            let mut buf = vec![0u8; 64 * 1024];
            match file.read_buf(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    offset += n as u64;
                    Some(bytes::Bytes::from(buf[..n].to_vec()))
                }
                Err(_) => None,
            }
        };
        match chunk {
            Some(bytes) => {
                if sink.send(axum::extract::ws::Message::Binary(bytes)).await.is_err() {
                    return;
                }
            }
            None => {
                if saw_terminal {
                    break;
                }
                let running = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&job_id);
                if !running {
                    saw_terminal = true;
                    continue;
                }
                wait_for_job_event(&state, &job_id, MODEL_JOB_TAIL_FALLBACK_MS).await;
            }
        }
    }
    let final_row = get_job(&state, &job_id);
    let _ = sink
        .send(axum::extract::ws::Message::Text(
            serde_json::to_string(&json!({
                "type": "end",
                "status": final_row.as_ref().and_then(|r| r.get("status")).unwrap_or(&json!("done")),
                "error": final_row.as_ref().and_then(|r| r.get("error")).unwrap_or(&Value::Null),
            }))
            .unwrap()
            .into(),
        ))
        .await;
    let _ = stream.next().await;
}

// ── Pending sends ────────────────────────────────────────────────────────────

pub fn register_pending_send(state: &AppState, chat_id: &str, generation_id: Option<&str>) -> (StatusCode, Value) {
    if chat_id.is_empty() {
        return (StatusCode::BAD_REQUEST, json!({ "error": "chatId is required" }));
    }
    let conn = state.db.conn();
    let _ = conn.execute(
        "INSERT INTO pending_sends (chat_id, generation_id, created_at) VALUES (?1, ?2, ?3) ON CONFLICT(chat_id) DO UPDATE SET generation_id = excluded.generation_id, created_at = excluded.created_at",
        params![chat_id, generation_id, now_ms() as i64],
    );
    (StatusCode::OK, json!({ "success": true }))
}

pub fn list_pending_sends(state: &AppState) -> Vec<Value> {
    let conn = state.db.conn();
    conn.prepare("SELECT chat_id, generation_id, created_at FROM pending_sends ORDER BY created_at ASC")
        .and_then(|mut s| s.query_map([], |r| Ok(json!({ "chatId": r.get::<_, String>(0)?, "generationId": r.get::<_, Option<String>>(1)?, "createdAt": r.get::<_, i64>(2)? })))
            .map(|rows| rows.filter_map(|r| r.ok()).collect()))
        .unwrap_or_default()
}

pub fn clear_pending_send(state: &AppState, chat_id: &str) -> Value {
    let conn = state.db.conn();
    let _ = conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1", params![chat_id]);
    json!({ "success": true })
}

pub fn clear_pending_send_generation(state: &AppState, chat_id: &str, generation_id: &str) -> Value {
    let conn = state.db.conn();
    let changed = conn
        .execute("DELETE FROM pending_sends WHERE chat_id = ?1 AND generation_id = ?2", params![chat_id, generation_id])
        .unwrap_or(0);
    json!({ "cleared": changed > 0 })
}

/// `generation_id`: `None` claims any pending send for `chat_id`;
/// `Some(None)` matches only `generation_id IS NULL`; `Some(Some(gid))` matches exact `gid`.
pub fn claim_pending_send(state: &AppState, chat_id: &str, generation_id: Option<Option<&str>>) -> Value {
    let conn = state.db.conn();
    let changed = match generation_id {
        Some(Some(gid)) => conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1 AND generation_id = ?2", params![chat_id, gid]).unwrap_or(0),
        Some(None) => conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1 AND generation_id IS NULL", params![chat_id]).unwrap_or(0),
        None => conn.execute("DELETE FROM pending_sends WHERE chat_id = ?1", params![chat_id]).unwrap_or(0),
    };
    json!({ "claimed": changed > 0 })
}

/// Mirror server/node/model-jobs.cjs `pendingSendLimiter` (30 req / 30 s,
/// `skipSuccessfulRequests: true`): check before auth, refund on 2xx/3xx.
fn pending_send_key(headers: &HeaderMap) -> String {
    let ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| headers.get("x-real-ip").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("local");
    format!("pending-sends:{ip}")
}

fn with_pending_send_limit(state: &AppState, headers: &HeaderMap, run: impl FnOnce() -> Response) -> Response {
    let key = pending_send_key(headers);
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

pub async fn create_pending_send_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    with_pending_send_limit(&state, &headers, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let (status, body) = register_pending_send(&state, body.get("chatId").and_then(|v| v.as_str()).unwrap_or(""), body.get("generationId").and_then(|v| v.as_str()));
        (status, Json(body)).into_response()
    })
}

pub async fn list_pending_sends_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    with_pending_send_limit(&state, &headers, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        Json(json!({ "pendingSends": list_pending_sends(&state) })).into_response()
    })
}

pub async fn delete_pending_send_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(chat_id): axum::extract::Path<String>) -> Response {
    with_pending_send_limit(&state, &headers, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        Json(clear_pending_send(&state, &chat_id)).into_response()
    })
}

pub async fn delete_pending_send_generation_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(chat_id): axum::extract::Path<String>, body: Json<Value>) -> Response {
    with_pending_send_limit(&state, &headers, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let Some(generation_id) = body.get("generationId").and_then(|v| v.as_str()) else {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "generationId is required" }))).into_response();
        };
        Json(clear_pending_send_generation(&state, &chat_id, generation_id)).into_response()
    })
}

pub async fn claim_pending_send_generation_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(chat_id): axum::extract::Path<String>, body: Json<Value>) -> Response {
    with_pending_send_limit(&state, &headers, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let generation_id = match body.get("generationId") {
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.as_str())),
            _ => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "generationId is required" }))).into_response(),
        };
        Json(claim_pending_send(&state, &chat_id, generation_id)).into_response()
    })
}

pub async fn claim_pending_send_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(chat_id): axum::extract::Path<String>) -> Response {
    with_pending_send_limit(&state, &headers, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        Json(claim_pending_send(&state, &chat_id, None)).into_response()
    })
}

pub async fn cleanup_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(MODEL_JOB_CLEANUP_INTERVAL_MS));
    loop {
        tick.tick().await;
        cleanup_terminal_jobs(&state);
    }
}

pub fn init(state: &AppState) {
    open_schema(&state.db);
    mark_running_jobs_failed(state, "server restart");
    cleanup_terminal_jobs(state);
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let headers = HeaderMap::new();
        for _ in 0..35 {
            let res = with_pending_send_limit(&state, &headers, || StatusCode::OK.into_response());
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(res.headers().get("ratelimit-limit").unwrap(), "30");
        }
        for _ in 0..30 {
            let res = with_pending_send_limit(&state, &headers, || StatusCode::BAD_REQUEST.into_response());
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        let blocked = with_pending_send_limit(&state, &headers, || StatusCode::BAD_REQUEST.into_response());
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        // Null generationId must not claim a non-null generation row (matches model-jobs.cjs).
        let (st, _) = register_pending_send(&state, "chat-x", Some("gen-1"));
        assert_eq!(st, StatusCode::OK);
        assert_eq!(claim_pending_send(&state, "chat-x", Some(None)), json!({ "claimed": false }));
        assert_eq!(claim_pending_send(&state, "chat-x", Some(Some("gen-1"))), json!({ "claimed": true }));
        assert_eq!(claim_pending_send(&state, "chat-x", Some(Some("gen-1"))), json!({ "claimed": false }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_path_rejects_traversal_and_symlinks_and_caps_rate_limit() {
        let dir = std::env::temp_dir().join(format!("prust-mj-sec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let state = AppState::new(db, dir.clone(), None);

        let valid_id = uuid::Uuid::new_v4().to_string();
        let ok_path = journal_path(&state, &valid_id).unwrap();
        assert!(ok_path.ends_with(format!("{valid_id}.journal")));

        for bad in ["../escape", "a/b", "a\\b", "bad.id", "a\0b", "", &"a".repeat(129)] {
            assert!(journal_path(&state, bad).is_err(), "expected error for job id {bad:?}");
        }

        #[cfg(unix)]
        {
            let outside = std::env::temp_dir().join(format!("prust-mj-out-{}", uuid::Uuid::new_v4()));
            std::fs::write(&outside, b"secret").unwrap();
            let sym_id = "sym_job_1";
            let sym_path = state.model_jobs.journal_dir.join(format!("{sym_id}.journal"));
            std::os::unix::fs::symlink(&outside, &sym_path).unwrap();
            assert!(journal_path(&state, sym_id).is_err());
            let _ = std::fs::remove_file(&outside);
        }

        let peer: std::net::SocketAddr = "127.0.0.1:42424".parse().unwrap();
        for _ in 0..MODEL_JOB_RATE_LIMIT {
            assert!(check_model_job_limit(&state, Some(peer)).is_none());
        }
        let blocked = check_model_job_limit(&state, Some(peer)).unwrap();
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(blocked.headers().get("ratelimit-limit").unwrap(), "600");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persists_decoupled_streaming_and_escape_output_flags() {
        let dir = std::env::temp_dir().join(format!("prust-mj-flags-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let state = AppState::new(db, dir.clone(), None);
        init(&state);
        let res = create_job(
            &state,
            &CreateJobArgs {
                target_url: "https://api.example.com/v1/chat",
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
        );
        assert_eq!(res.status, StatusCode::OK);
        let job_id = res.job_id.unwrap();
        let job = get_job(&state, &job_id).unwrap();
        assert_eq!(job["streaming"], json!(true));
        assert_eq!(job["decoupledStreaming"], json!(true));
        assert_eq!(job["escapeOutput"], json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }
}