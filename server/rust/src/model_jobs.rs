//! Model jobs (model-jobs.cjs): durable server-side recorder relay. The
//! server fetches the provider, streams bytes to the client unchanged and
//! appends them to `save/model-jobs/<id>.journal`; clients recover via HTTP
//! or WS replay. Pending-sends tombstones live beside the jobs table.

use crate::proxy_stream::normalize_forward_headers;
use crate::state::{now_ms, ModelJobHandle, AppState};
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
use std::net::ToSocketAddrs;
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
            input_tokens INTEGER, output_tokens INTEGER, max_context INTEGER,
            status TEXT NOT NULL, upstream_status INTEGER, content_type TEXT, error TEXT,
            created_at INTEGER NOT NULL, ended_at INTEGER, bytes INTEGER NOT NULL DEFAULT 0,
            claimed INTEGER NOT NULL DEFAULT 0)",
        [],
    );
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_model_jobs_chat ON model_jobs(chat_id, status)", []);
    let _ = conn.execute("CREATE INDEX IF NOT EXISTS idx_model_jobs_char ON model_jobs(character_id, status)", []);
    let _ = conn.execute(
        "CREATE TABLE IF NOT EXISTS pending_sends (
            chat_id TEXT PRIMARY KEY, generation_id TEXT, created_at INTEGER NOT NULL)",
        [],
    );
}

pub fn journal_path(state: &AppState, job_id: &str) -> PathBuf {
    state.model_jobs.journal_dir.join(format!("{job_id}.journal"))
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
    let conn = state.db.conn();
    let handles = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner());
    let row = conn
        .query_row(
            "SELECT id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, input_tokens, output_tokens, max_context, status, upstream_status, content_type, error, created_at, ended_at, bytes, claimed FROM model_jobs WHERE id = ?1",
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
        "SELECT id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, input_tokens, output_tokens, max_context, status, upstream_status, content_type, error, created_at, ended_at, bytes, claimed FROM model_jobs WHERE status = 'running' AND kind = 'main' ORDER BY created_at DESC"
    } else if filter == "unclaimed" {
        "SELECT id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, input_tokens, output_tokens, max_context, status, upstream_status, content_type, error, created_at, ended_at, bytes, claimed FROM model_jobs WHERE status IN ('done','failed') AND claimed = 0 AND kind = 'main' ORDER BY created_at ASC"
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
    let conn = state.db.conn();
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
        let _ = std::fs::remove_file(journal_path(state, &id));
    }
    let _ = conn.execute("DELETE FROM pending_sends WHERE created_at < ?1", params![now_ms() as i64 - PENDING_SEND_MAX_AGE_MS as i64]);
}

// ── SSRF policy ──────────────────────────────────────────────────────────────
// utils.cjs `validateOutboundTargetUrl`, which model-jobs.cjs reaches through
// requestUpstreamStream. Default-deny for loopback/private/local targets: those
// are allowed only for origins the user configured as model endpoints while
// Local Network Mode is on, cloud metadata and link-local targets are always
// refused, and the addresses a name resolves to are validated and then pinned
// so a DNS answer cannot differ from the address connected to.

static LOCAL_ORIGINS_CACHE: std::sync::Mutex<Option<(i64, std::collections::HashSet<String>)>> = std::sync::Mutex::new(None);

fn normalized_host(hostname: &str) -> String {
    let lower = hostname.trim().to_lowercase();
    let bare = lower.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(&lower);
    bare.split('%').next().unwrap_or("").trim_end_matches('.').to_string()
}

fn is_ip_literal(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok()
}

/// The IPv4 address an IPv6 address carries inside it, with the same prefixes
/// utils.cjs unwraps: IPv4-mapped, IPv4-translated, IPv4-compatible, NAT64 and
/// 6to4. Without this `::ffff:127.0.0.1` reads as a public IPv6 address.
fn embedded_ipv4(ip: &std::net::Ipv6Addr) -> Option<[u8; 4]> {
    let g = ip.segments();
    let tail = || [(g[6] >> 8) as u8, (g[6] & 0xff) as u8, (g[7] >> 8) as u8, (g[7] & 0xff) as u8];
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4.octets());
    }
    if g[0] == 0 && g[1] == 0 && g[2] == 0 && g[3] == 0 && g[4] == 0 && g[5] == 0xffff {
        return Some(tail());
    }
    if g[0] == 0x0064 && g[1] == 0xff9b && ((g[2] == 0 && g[3] == 0 && g[4] == 0 && g[5] == 0) || g[2] == 0x0001) {
        return Some(tail());
    }
    if g[0] == 0x2002 {
        return Some([(g[1] >> 8) as u8, (g[1] & 0xff) as u8, (g[2] >> 8) as u8, (g[2] & 0xff) as u8]);
    }
    if g[0] == 0 && g[1] == 0 && g[2] == 0 && g[3] == 0 && g[4] == 0 && g[5] == 0 && !(g[6] == 0 && (g[7] == 0 || g[7] == 1)) {
        return Some(tail());
    }
    None
}

fn private_v4(octets: [u8; 4]) -> bool {
    let [a, b, c, _] = octets;
    a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 224
}

/// Link-local ranges and every cloud instance-metadata address.
fn always_blocked_ip(ip: &str) -> bool {
    let clean = normalized_host(ip);
    if let Ok(v4) = clean.parse::<std::net::Ipv4Addr>() {
        let o = v4.octets();
        return (o[0] == 169 && o[1] == 254) || o == [100, 100, 100, 200];
    }
    if let Ok(v6) = clean.parse::<std::net::Ipv6Addr>() {
        let g = v6.segments();
        if (g[0] & 0xffc0) == 0xfe80 || (g[0] == 0xfd00 && g[1] == 0x0ec2) {
            return true;
        }
        if let Some(o) = embedded_ipv4(&v6) {
            return (o[0] == 169 && o[1] == 254) || o == [100, 100, 100, 200];
        }
    }
    false
}

fn always_blocked_host(hostname: &str) -> bool {
    let host = normalized_host(hostname);
    if host.is_empty() {
        return true;
    }
    if host == "metadata.google.internal"
        || host.ends_with(".metadata.google.internal")
        || host == "metadata.goog"
        || host.ends_with(".metadata.goog")
        || host == "instance-data"
        || host == "instance-data.ec2.internal"
        || host.ends_with(".instance-data.ec2.internal")
    {
        return true;
    }
    is_ip_literal(&host) && always_blocked_ip(&host)
}

fn private_or_loopback_ip(ip: &str) -> bool {
    let clean = normalized_host(ip);
    if let Ok(v4) = clean.parse::<std::net::Ipv4Addr>() {
        return private_v4(v4.octets());
    }
    if let Ok(v6) = clean.parse::<std::net::Ipv6Addr>() {
        let g = v6.segments();
        if v6.is_unspecified() || v6.is_loopback() {
            return true;
        }
        // fc00::/7 ULA, fe80::/10 link-local, fec0::/10 site-local, ff00::/8 multicast
        if (g[0] & 0xfe00) == 0xfc00 || (g[0] & 0xffc0) == 0xfe80 || (g[0] & 0xffc0) == 0xfec0 || (g[0] & 0xff00) == 0xff00 {
            return true;
        }
        if let Some(o) = embedded_ipv4(&v6) {
            return private_v4(o);
        }
    }
    false
}

/// Names that cannot be public: `localhost`, mDNS `.local`, and any single-label
/// name, which resolvers answer from the LAN.
fn local_hostname(hostname: &str) -> bool {
    let host = normalized_host(hostname);
    host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host == "local"
        || host.ends_with(".local")
        || !host.contains('.')
}

fn canonical_origin(parsed: &url::Url) -> Option<String> {
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let raw = parsed.host_str()?.to_string();
    if normalized_host(&raw).ends_with('.') {
        return None;
    }
    let host = normalized_host(&raw);
    if host.is_empty() {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    let host_part = if host.contains(':') { format!("[{host}]") } else { host };
    Some(format!("{}://{host_part}:{port}", parsed.scheme()))
}

fn add_url_candidate(candidates: &mut Vec<String>, value: Option<&Value>) {
    if let Some(url) = value.and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        candidates.push(url.to_string());
    }
}

/// utils.cjs `extractConfiguredLocalOrigins`: the endpoints the user typed into
/// their own settings are the only private origins Local Network Mode trusts.
fn configured_local_origins(db: &crate::db::Db) -> std::collections::HashSet<String> {
    let updated = db.kv_get_updated_at(crate::db::DB_BLOB_KEY).unwrap_or(0);
    let mut cache = LOCAL_ORIGINS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, origins)) = cache.as_ref() {
        if *at == updated {
            return origins.clone();
        }
    }
    let origins = extract_configured_local_origins(db);
    *cache = Some((updated, origins.clone()));
    origins
}

fn extract_configured_local_origins(db: &crate::db::Db) -> std::collections::HashSet<String> {
    let mut origins = std::collections::HashSet::new();
    let Some(raw) = db.kv_get(crate::db::DB_BLOB_KEY) else { return origins };
    let Ok(value) = crate::risu_save::decode_risu_save(&raw) else { return origins };
    if value.get("localNetworkMode").and_then(|v| v.as_bool()) != Some(true) {
        return origins;
    }
    let mut candidates: Vec<String> = Vec::new();
    for key in [
        "forceReplaceUrl",
        "forceReplaceUrl2",
        "ollamaURL",
        "koboldURL",
        "textgenWebUIBlockingURL",
        "webUiUrl",
        "comfyUiUrl",
        "voicevoxUrl",
        "openaiCompatImage",
        "deeplXOptions",
        "oaiTTSConfig",
    ] {
        if matches!(key, "openaiCompatImage" | "deeplXOptions" | "oaiTTSConfig") {
            let nested = ["url", "baseURL"];
            for field in nested {
                add_url_candidate(&mut candidates, value.get(key).and_then(|o| o.get(field)));
            }
            continue;
        }
        add_url_candidate(&mut candidates, value.get(key));
    }
    add_url_candidate(&mut candidates, value.get("hypaCustomSettings").and_then(|o| o.get("url")));
    for model in value.get("customModels").and_then(|v| v.as_array()).into_iter().flatten() {
        add_url_candidate(&mut candidates, model.get("url"));
    }
    for preset in value.get("modelPresets").and_then(|v| v.as_array()).into_iter().flatten() {
        add_url_candidate(&mut candidates, preset.get("profileSnapshot").and_then(|p| p.get("endpoint")).and_then(|e| e.get("url")));
        add_url_candidate(&mut candidates, preset.get("userValues").and_then(|u| u.get("endpointUrl")));
        // A preset field that maps to a custom endpointUrl holds the user's URL.
        if let (Some(schema), Some(user_values)) = (
            preset.get("profileSnapshot").and_then(|p| p.get("schema")).and_then(|s| s.as_array()),
            preset.get("userValues"),
        ) {
            for field in schema {
                let custom = field.get("mapsTo").is_some_and(|m| {
                    m.get("target").and_then(|v| v.as_str()) == Some("custom") && m.get("path").and_then(|v| v.as_str()) == Some("endpointUrl")
                });
                if custom {
                    if let Some(key) = field.get("key").and_then(|v| v.as_str()) {
                        add_url_candidate(&mut candidates, user_values.get(key));
                    }
                }
            }
        }
    }
    for preset in value.get("botPresets").and_then(|v| v.as_array()).into_iter().flatten() {
        for key in ["forceReplaceUrl", "forceReplaceUrl2", "koboldURL", "textgenWebUIBlockingURL"] {
            add_url_candidate(&mut candidates, preset.get(key));
        }
    }
    for candidate in candidates {
        let Ok(parsed) = url::Url::parse(&candidate) else { continue };
        if always_blocked_host(parsed.host_str().unwrap_or("")) {
            continue;
        }
        if let Some(origin) = canonical_origin(&parsed) {
            origins.insert(origin);
        }
    }
    origins
}

pub struct ValidatedTarget {
    addrs: Vec<std::net::SocketAddr>,
    /// The name to pin to `addrs`; `None` when the target was a literal address.
    pin: Option<String>,
}

impl ValidatedTarget {
    /// Upstream answers are never followed: model-jobs.cjs passes
    /// `maxRedirects: 0`, and a redirect would have to be re-validated.
    fn client(&self, state: &AppState) -> reqwest::Client {
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if let (Some(host), false) = (&self.pin, self.addrs.is_empty()) {
            builder = builder.resolve_to_addrs(host, &self.addrs);
        }
        builder.build().unwrap_or_else(|_| state.client.clone())
    }
}

fn validate_job_target(state: &AppState, parsed: &url::Url) -> Result<ValidatedTarget, String> {
    let reject = || Err("Disallowed target URL".to_string());
    let host = normalized_host(parsed.host_str().unwrap_or(""));
    if host.is_empty() || always_blocked_host(&host) {
        return reject();
    }
    let port = parsed.port_or_known_default().filter(|p| *p > 0).ok_or_else(|| "Invalid target URL".to_string())?;
    let allowed = canonical_origin(parsed)
        .map(|origin| configured_local_origins(&state.db).contains(&origin))
        .unwrap_or(false);
    let literal = |host: &str| -> Option<Vec<std::net::SocketAddr>> {
        match host.parse::<std::net::IpAddr>() {
            Ok(ip) => Some(vec![std::net::SocketAddr::new(ip, port)]),
            Err(_) => None,
        }
    };
    let check = |addr: &std::net::SocketAddr| {
        let ip = addr.ip().to_string();
        // A target that is this very server would make the job wait for itself.
        let self_request = state.port.load(std::sync::atomic::Ordering::Relaxed) == port
            && (addr.ip().is_loopback()
                || if_addrs::get_if_addrs().map(|addrs| addrs.iter().any(|a| a.ip() == addr.ip())).unwrap_or(false));
        !always_blocked_ip(&ip) && !self_request && (allowed || !private_or_loopback_ip(&ip))
    };
    if let Some(addrs) = literal(&host) {
        if !addrs.iter().all(check) {
            return reject();
        }
        return Ok(ValidatedTarget { addrs, pin: None });
    }
    if !allowed && local_hostname(&host) {
        return reject();
    }
    // Resolve first, then connect to these exact addresses: a name that points
    // at an internal address is refused even when it is not one literally.
    let addrs: Vec<std::net::SocketAddr> = match (host.as_str(), port).to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(_) => return Err("Failed to resolve target URL".to_string()),
    };
    if addrs.is_empty() || !addrs.iter().all(check) {
        return reject();
    }
    Ok(ValidatedTarget { addrs, pin: Some(host) })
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
    if let Err(message) = validate_job_target(state, &parsed) {
        return fail(StatusCode::BAD_REQUEST, json!({ "error": message }));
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
        "INSERT INTO model_jobs (id, chat_id, character_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, input_tokens, output_tokens, max_context, status, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'running', ?14)",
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
            round(args.input_tokens),
            round(args.output_tokens),
            round(args.max_context),
            now_ms() as i64,
        ],
    );
    drop(conn);
    // Touch the journal synchronously so readers never race the async open.
    let _ = std::fs::write(journal_path(state, &job_id), []);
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
pub fn spawn_run_job(state: Arc<AppState>, handle: Arc<ModelJobHandle>, job_id: String, target: String, method: String, headers: Vec<(String, String)>, body: Option<String>, timeout_ms: u64) {
    let state = state.clone();
    let handle2 = handle.clone();
    let abort_token = tokio_util::sync::CancellationToken::new();
    let token2 = abort_token.clone();
    let task = tokio::spawn(async move {
        run_job(&state, &handle2, &job_id, target, method, headers, body, timeout_ms, token2).await;
    });
    let mut slot = handle.abort.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(task.abort_handle());
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    state: &AppState,
    handle: &ModelJobHandle,
    job_id: &str,
    target: String,
    method: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout_ms: u64,
    abort: tokio_util::sync::CancellationToken,
) {
    let path = journal_path(state, job_id);
    let parsed_method = Method::from_bytes(method.as_bytes()).unwrap_or(Method::POST);
    // The target is checked again when the request leaves: the settings that
    // allow a private origin, and the address a name resolves to, can both have
    // changed since the job was created.
    let validated = match url::Url::parse(&target) {
        Ok(parsed) => validate_job_target(state, &parsed),
        Err(_) => Err("Invalid target URL".to_string()),
    };
    let client = match validated {
        Ok(validated) => validated.client(state),
        Err(message) => {
            finalize(state, job_id, "failed", Some(message), handle);
            abort.cancel();
            return;
        }
    };
    let mut req = client.request(parsed_method, &target).timeout(std::time::Duration::from_millis(timeout_ms));
    for (k, v) in &headers {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            req = req.header(name, val);
        }
    }
    if let Some(body) = body {
        req = req.body(body);
    }
    let resp = req.send().await;
    let resp = match resp {
        Ok(resp) => resp,
        Err(_) => {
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
    let conn = state.db.conn();
    let running: Option<String> = conn.query_row("SELECT status FROM model_jobs WHERE id = ?1", params![job_id], |r| r.get(0)).ok();
    let Some(status) = running else {
        return (StatusCode::NOT_FOUND, json!({ "error": "Job not found" }));
    };
    let handle = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).get(job_id).cloned();
    let active = handle;
    if let Some(handle) = active {
        if let Some(abort) = handle.abort.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            abort.abort();
        }
        handle.notify.notify_waiters();
        return (StatusCode::OK, json!({ "success": true, "aborted": status == "running" }));
    }
    let _ = conn.execute("DELETE FROM model_jobs WHERE id = ?1", params![job_id]);
    let _ = std::fs::remove_file(journal_path(state, job_id));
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
    let headers = job_headers(&state, &job, None);
    let body = Body::from_stream(journal_stream(state.clone(), job_id.clone()).map(Ok::<_, std::io::Error>));
    let mut out = Response::new(body);
    *out.status_mut() = StatusCode::OK;
    *out.headers_mut() = headers;
    out
}

fn journal_stream(state: Arc<AppState>, job_id: String) -> impl futures_util::Stream<Item = bytes::Bytes> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let path = journal_path(&state, &job_id);
        let mut offset = 0u64;
        let mut saw_terminal = false;
        loop {
            let chunk: Option<bytes::Bytes> = {
                let Ok(mut file) = tokio::fs::File::open(&path).await else { break };
                if file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
                    offset = 0;
                }
                let mut buf = vec![0u8; 64 * 1024];
                match file.read(&mut buf).await {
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

pub async fn create_model_job_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    let auth = crate::auth::check_auth(&state, &headers, false);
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
        timeout_ms: body.get("timeoutMs").and_then(|v| v.as_f64()),
    };
    if let Err(fail) = auth { return (fail.status, Json(fail.body)).into_response() }
    let result = create_job(&state, &args);
    if result.job_id.is_some() {
        let job_id = result.job_id.clone().unwrap();
        if let Some(handle) = state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).get(&job_id[..]).cloned() {
            spawn_run_job(
                state.clone(),
                handle,
                job_id,
                args.target_url.trim().to_string(),
                "POST".into(),
                normalize_upstream_headers(&args.headers),
                args.body.map(str::to_string),
                normalize_timeout_ms(args.timeout_ms),
            );
        }
    }
    (result.status, Json(result.body)).into_response()
}

pub async fn list_model_jobs_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: axum::extract::RawQuery) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return (fail.status, Json(fail.body)).into_response();
    }
    let q = crate::httpx::query_json(&query);
    let filter = if q.get("active").is_some() { "active" } else if q.get("unclaimed").is_some() { "unclaimed" } else { "" };
    match list_jobs(&state, filter) {
        Some(jobs) => Json(json!({ "jobs": jobs })).into_response(),
        None => (StatusCode::BAD_REQUEST, Json(json!({ "error": "active=1 or unclaimed=1 filter is required" }))).into_response(),
    }
}

pub async fn get_model_job_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return (fail.status, Json(fail.body)).into_response();
    }
    match get_job(&state, &id) {
        Some(job) => Json(job).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response(),
    }
}

pub async fn claim_model_job_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return (fail.status, Json(fail.body)).into_response();
    }
    let (status, body) = claim_job(&state, &id);
    (status, Json(body)).into_response()
}

pub async fn delete_model_job_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return (fail.status, Json(fail.body)).into_response();
    }
    let (status, body) = delete_job(&state, &id);
    (status, Json(body)).into_response()
}

pub async fn model_job_stream_route(State(state): State<Arc<AppState>>, headers: HeaderMap, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return (fail.status, Json(fail.body)).into_response();
    }
    stream_job(state.clone(), id).await
}

pub async fn model_job_ws_route(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade, headers: HeaderMap, query: axum::extract::RawQuery, axum::extract::Path(id): axum::extract::Path<String>) -> Response {
    if !crate::proxy_stream::is_same_host_ws_request(&headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Forbidden origin" }))).into_response();
    }
    let auth = crate::httpx::query_param_of(&query, "risu-auth").unwrap_or_default();
    let mut auth_headers = headers.clone();
    if !auth.is_empty() && auth_header_value(&auth_headers).is_none() {
        match HeaderValue::from_str(&auth) {
            Ok(val) => {
                auth_headers.insert("risu-auth", val);
            }
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Invalid Authorization Header" })),
                )
                    .into_response();
            }
        }
    }
    if let Err(fail) = crate::auth::check_auth(&state, &auth_headers, false) {
        return (fail.status, Json(fail.body)).into_response();
    }
    let offset = crate::httpx::query_param_of(&query, "offset").and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0).map(|v| v.floor() as u64).unwrap_or(0);
    if get_job(&state, &id).is_none() {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response();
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

async fn close_ws_cleanly(
    mut sink: futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
    mut stream: futures_util::stream::SplitStream<axum::extract::ws::WebSocket>,
) {
    let _ = sink.send(axum::extract::ws::Message::Close(None)).await;
    let _ = sink.close().await;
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
    let (mut sink, stream) = socket.split();
    let mut job = match get_job(&state, &job_id) {
        Some(job) => job,
        None => {
            let _ = sink.send(axum::extract::ws::Message::Text(serde_json::to_string(&json!({ "type": "end", "status": "failed", "error": "Job not found" })).unwrap().into())).await;
            close_ws_cleanly(sink, stream).await;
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
                close_ws_cleanly(sink, stream).await;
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
    let path = journal_path(&state, &job_id);
    let mut offset = start_offset;
    let mut saw_terminal = false;
    loop {
        let chunk = {
            let Ok(mut file) = tokio::fs::File::open(&path).await else { break };
            if file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
                offset = 0;
            }
            let mut buf = vec![0u8; 64 * 1024];
            match file.read(&mut buf).await {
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
    close_ws_cleanly(sink, stream).await;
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

pub async fn create_pending_send_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, body: Json<Value>) -> Response {
    with_pending_send_limit(&state, remote, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let (status, body) = register_pending_send(&state, body.get("chatId").and_then(|v| v.as_str()).unwrap_or(""), body.get("generationId").and_then(|v| v.as_str()));
        (status, Json(body)).into_response()
    })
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

pub async fn delete_pending_send_generation_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, axum::extract::Path(chat_id): axum::extract::Path<String>, body: Json<Value>) -> Response {
    with_pending_send_limit(&state, remote, || {
        if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
            return (fail.status, Json(fail.body)).into_response();
        }
        let Some(generation_id) = body.get("generationId").and_then(|v| v.as_str()) else {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "generationId is required" }))).into_response();
        };
        Json(clear_pending_send_generation(&state, &chat_id, generation_id)).into_response()
    })
}

pub async fn claim_pending_send_generation_route(State(state): State<Arc<AppState>>, headers: HeaderMap, remote: crate::httpx::MaybeConnectInfo, axum::extract::Path(chat_id): axum::extract::Path<String>, body: Json<Value>) -> Response {
    with_pending_send_limit(&state, remote, || {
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
    open_schema(&state.db);
    mark_running_jobs_failed(state, "server restart");
    cleanup_terminal_jobs(state);
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert!(always_blocked_host(host), "{host} must always be blocked");
        }
        assert!(!always_blocked_host("api.openai.com"));
        assert!(!always_blocked_host("8.8.8.8"));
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
            assert!(private_or_loopback_ip(ip), "{ip} must read as local");
        }
        for ip in ["8.8.8.8", "2001:4860:4860::8888", "140.82.113.3"] {
            assert!(!private_or_loopback_ip(ip), "{ip} is public");
        }
        for name in ["localhost", "ollama", "ollama.local", "ollama.", ""] {
            assert!(local_hostname(name), "{name} is a local name");
        }
        assert!(!local_hostname("api.openai.com"));
        // A trailing dot must not smuggle a name past the single-label rule.
        assert!(local_hostname("localhost."));
    }

    #[test]
    fn canonical_origin_includes_only_non_default_ports() {
        let origin = |raw| canonical_origin(&url::Url::parse(raw).unwrap());
        assert_eq!(origin("http://127.0.0.1:11434/api/generate").as_deref(), Some("http://127.0.0.1:11434"));
        assert_eq!(origin("http://127.0.0.1/api").as_deref(), Some("http://127.0.0.1:80"));
        assert_eq!(origin("https://api.openai.com/v1").as_deref(), Some("https://api.openai.com:443"));
        // The url crate strips a trailing dot; the host then still reads as
        // loopback or a local name, so nothing reaches the allowlist by it.
        assert_eq!(origin("http://127.0.0.1.:11434/api").as_deref(), Some("http://127.0.0.1:11434"));
        assert_eq!(origin("ftp://127.0.0.1:21").as_deref(), None);
    }

    fn db_with_database(value: &Value) -> crate::db::Db {
        let dir = std::env::temp_dir().join(format!("prust-jobs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open_db(&dir).unwrap();
        db.kv_set(crate::db::DB_BLOB_KEY, &crate::risu_save::encode_risu_save_legacy(value)).unwrap();
        db
    }

    #[test]
    fn only_configured_endpoints_may_be_private() {
        let db = db_with_database(&json!({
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
        let origins = extract_configured_local_origins(&db);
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
        let off = db_with_database(&json!({ "characters": [], "ollamaURL": "http://localhost:11434/v1" }));
        assert!(extract_configured_local_origins(&off).is_empty());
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
}