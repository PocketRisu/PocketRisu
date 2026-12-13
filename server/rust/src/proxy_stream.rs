//! Proxy layer (server.cjs `/proxy`, `/proxy2`, `/hub-proxy/*`,
//! `/proxy-stream-jobs`): reverse proxy with risu-header forwarding, idle
//! bound, local-network allowlist, hub relay and WS fan-out stream jobs.

use crate::auth::{auth_header, check_auth, AuthFail};
use crate::state::{now_ms, AppState, ProxyJob};
use axum::{
    body::Body,
    extract::{State, WebSocketUpgrade},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::{SinkExt, StreamExt};
use percent_encoding::percent_decode_str;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::sync::mpsc;

pub const HUB_URL: &str = "https://sv.risuai.xyz";
pub const PROXY_IDLE_TIMEOUT_MS: u64 = 600_000;
pub const PROXY_STREAM_DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub const PROXY_STREAM_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const PROXY_STREAM_DEFAULT_HEARTBEAT_SEC: u64 = 15;
pub const PROXY_STREAM_HEARTBEAT_MIN_SEC: u64 = 5;
pub const PROXY_STREAM_HEARTBEAT_MAX_SEC: u64 = 60;
pub const PROXY_STREAM_MAX_ACTIVE_JOBS: usize = 64;
pub const PROXY_STREAM_MAX_BODY_BASE64_BYTES: usize = 8 * 1024 * 1024;

const FORWARD_HEADER_STRIP_LIST: &[&str] = &[
    "risu-auth", "risu-timeout-ms", "risu-url", "risu-header", "risu-location", "cookie", "host",
    "connection", "content-length", "transfer-encoding", "keep-alive", "proxy-connection", "te",
    "trailer", "upgrade", "proxy-authenticate", "proxy-authorization",
];

const FALLBACK_REQ_HEADER_STRIP_LIST: &[&str] =
    &["cookie", "origin", "referer", "x-risu-node-path", "x-session-id", "x-user-active"];

fn auth_fail_response(fail: AuthFail) -> Response {
    (fail.status, Json(fail.body)).into_response()
}

fn bad_request(error: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
}

/// Mirror server.cjs `isSameHostBrowserRequest`: reject cross-site browser WS
/// upgrades (`sec-fetch-site: cross-site` or `origin` host:port != `Host`),
/// while allowing non-browser clients that omit `Origin`.
pub fn is_same_host_ws_request(headers: &HeaderMap) -> bool {
    if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.eq_ignore_ascii_case("cross-site"))
    {
        return false;
    }
    let Some(origin) = headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    let req_host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(|h| h.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if req_host.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(origin) else { return false };
    let Some(origin_host) = parsed.host_str() else { return false };
    let origin_authority = match parsed.port() {
        Some(port) => format!("{}:{}", origin_host.to_ascii_lowercase(), port),
        None => origin_host.to_ascii_lowercase(),
    };
    origin_authority == req_host
}

// ── Forward headers ──────────────────────────────────────────────────────────

pub fn normalize_forward_headers(input: &Value) -> Vec<(String, String)> {
    let Some(map) = input.as_object() else { return Vec::new() };
    map.iter()
        .filter(|(_, v)| v.is_string())
        .filter(|(k, _)| !FORWARD_HEADER_STRIP_LIST.contains(&k.to_lowercase().as_str()))
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect()
}

fn has_header_ci(headers: &[(String, String)], target: &str) -> bool {
    headers.iter().any(|(k, _)| k.to_lowercase() == target)
}

pub fn build_reverse_proxy_headers(
    req_headers: &[(String, String)],
    risu_header_raw: Option<&str>,
    client_ip: &str,
) -> Result<Vec<(String, String)>, Response> {
    let header: Vec<(String, String)> = if let Some(raw) = risu_header_raw.filter(|s| !s.is_empty()) {
        let decoded = percent_decode_str(raw).decode_utf8().map_err(|_| bad_request("Invalid risu-header"))?;
        let parsed: Value = serde_json::from_str(&decoded).map_err(|_| bad_request("Invalid risu-header"))?;
        if !parsed.is_object() {
            return Err(bad_request("Invalid risu-header"));
        }
        normalize_forward_headers(&parsed)
    } else {
        let map: Map<String, Value> = req_headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        normalize_forward_headers(&Value::Object(map))
            .into_iter()
            .filter(|(k, _)| !FALLBACK_REQ_HEADER_STRIP_LIST.contains(&k.to_lowercase().as_str()))
            .collect()
    };
    let mut header = header;
    for (name, value) in req_headers {
        let lower = name.to_lowercase();
        if lower == "x-risu-tk" && !has_header_ci(&header, "x-risu-tk") {
            header.push(("x-risu-tk".into(), value.clone()));
        }
        if lower == "risu-location" && !has_header_ci(&header, "risu-location") {
            header.push(("risu-location".into(), value.clone()));
        }
    }
    if !client_ip.is_empty() && !has_header_ci(&header, "x-forwarded-for") {
        header.push(("x-forwarded-for".into(), client_ip.to_string()));
    }
    Ok(header)
}

pub fn get_request_timeout_ms(timeout_header: Option<&str>) -> Option<u64> {
    let parsed: i64 = timeout_header?.trim().parse().ok()?;
    if parsed > 0 { Some(parsed as u64) } else { None }
}

// ── Target URL rules ─────────────────────────────────────────────────────────

pub fn is_private_ipv4_host(hostname: &str) -> bool {
    let parts: Vec<&str> = hostname.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let octets: Vec<u16> = parts.iter().filter_map(|p| p.parse().ok()).collect();
    if octets.len() != 4 || octets.iter().any(|o| *o > 255) {
        return false;
    }
    let [a, b, c, d] = [octets[0], octets[1], octets[2], octets[3]];
    if a == 10 || a == 127 || a == 0 {
        return true;
    }
    if a == 192 && b == 168 {
        return true;
    }
    if a == 172 && (16..=31).contains(&b) {
        return true;
    }
    if a == 169 && b == 254 {
        return !(c == 169 && d == 254);
    }
    false
}

pub fn is_local_network_host(hostname: &str) -> bool {
    let bare = hostname.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(hostname);
    let host = bare.to_lowercase().trim_end_matches('.').split('%').next().unwrap().to_string();
    if host == "localhost" || host == "::1" || host.ends_with(".local") {
        return true;
    }
    if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') && !host.contains('.') {
        return true;
    }
    if host.contains(':') {
        if let Some(mapped) = host.strip_prefix("::ffff:") {
            if mapped.chars().all(|c| c.is_ascii_digit() || c == '.') {
                return is_private_ipv4_host(mapped);
            }
            let parts: Vec<&str> = mapped.split(':').collect();
            if parts.len() == 2 {
                if let (Ok(hi), Ok(lo)) = (u16::from_str_radix(parts[0], 16), u16::from_str_radix(parts[1], 16)) {
                    return is_private_ipv4_host(&format!("{}.{}.{}.{}", (hi >> 8) & 0xff, hi & 0xff, (lo >> 8) & 0xff, lo & 0xff));
                }
            }
            return false;
        }
        if host.starts_with("fc") || host.starts_with("fd") {
            return true;
        }
        if host.starts_with("fe8") || host.starts_with("fe9") || host.starts_with("fea") || host.starts_with("feb") {
            return true;
        }
        return host == "::1";
    }
    is_private_ipv4_host(&host)
}

pub fn sanitize_target_url(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    if !is_local_network_host(parsed.host_str()?) {
        return None;
    }
    let mut out = parsed.clone();
    out.set_username("").ok()?;
    out.set_password(None).ok()?;
    Some(out.to_string())
}

pub fn normalize_target_host(hostname: &str) -> String {
    hostname.to_lowercase().trim_matches(|c| c == '[' || c == ']').split('%').next().unwrap().to_string()
}

pub fn is_blocked_proxy_metadata_host(hostname: &str) -> bool {
    matches!(
        normalize_target_host(hostname).as_str(),
        "169.254.169.254"
            | "::ffff:169.254.169.254"
            | "::ffff:a9fe:a9fe"
            | "169.254.170.2"
            | "::ffff:169.254.170.2"
            | "::ffff:a9fe:aa02"
            | "fd00:ec2::254"
            | "metadata.google.internal"
            | "metadata.goog"
            | "100.100.100.200"
            | "::ffff:100.100.100.200"
            | "::ffff:6464:64c8"
    )
}

pub fn is_allowed_server_register_host(hostname: &str) -> bool {
    let h = hostname.to_lowercase().trim_end_matches('.').to_string();
    h == "sv.risuai.xyz" || h == "risuai.xyz" || h == "sionyw.com" || h.ends_with(".risuai.xyz") || h.ends_with(".sionyw.com")
}

pub fn is_self_server_target_url(port: u16, parsed: &url::Url) -> bool {
    let target_port = parsed.port_or_known_default().unwrap_or(0);
    if port == 0 || target_port != port {
        return false;
    }
    let h = normalize_target_host(parsed.host_str().unwrap_or(""));
    if h == "localhost" || h == "::1" || h == "0.0.0.0" || h == "::" || h == "::ffff:127.0.0.1" || is_private_ipv4_host(&h) {
        return true;
    }
    if_addrs::get_if_addrs()
        .map(|addrs| addrs.iter().any(|addr| normalize_target_host(&addr.ip().to_string()) == h))
        .unwrap_or(false)
}

// ── Reverse proxy ────────────────────────────────────────────────────────────

pub fn parse_proxy_target_url(headers: &HeaderMap, query: &Value) -> Result<url::Url, String> {
    let raw_url: String = if let Some(v) = headers.get("risu-url").and_then(|v| v.to_str().ok()) {
        percent_decode_str(v).decode_utf8().map(|s| s.into_owned()).map_err(|_| "Invalid risu-url encoding")?
    } else if let Some(u) = query.get("url").and_then(|u| u.as_str()) {
        u.to_string()
    } else {
        return Err("URL has no param".into());
    };
    if raw_url.is_empty() {
        return Err("URL has no param".into());
    }
    let parsed = url::Url::parse(&raw_url).map_err(|_| "Invalid proxy target URL")?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("Invalid proxy target URL".into());
    }
    Ok(parsed)
}

const STRIPPED_RESPONSE_HEADERS: &[&str] = &[
    "content-security-policy", "content-security-policy-report-only", "clear-site-data", "set-cookie",
    "cache-control", "expires", "cdn-cache-control", "cloudflare-cdn-cache-control", "surrogate-control",
    "edge-control", "x-accel-expires", "content-encoding", "content-length", "transfer-encoding",
];

fn relay_response(resp: reqwest::Response, strip: &[&str], extra: &[(&'static str, &'static str)]) -> Response {
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut out_headers = HeaderMap::new();
    for (name, value) in resp.headers().iter() {
        if strip.contains(&name.as_str()) {
            continue;
        }
        out_headers.append(name.clone(), value.clone());
    }
    for (name, value) in extra {
        out_headers.insert(HeaderName::from_static(name), HeaderValue::from_static(value));
    }
    let mut out = Response::new(Body::from_stream(resp.bytes_stream()));
    *out.status_mut() = status;
    *out.headers_mut() = out_headers;
    out
}

pub async fn reverse_proxy(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    query: axum::extract::RawQuery,
    body: Body,
) -> Response {
    let query_value = crate::httpx::query_json(&query);
    if let Err(fail) = check_auth(&state, &headers, false) {
        return auth_fail_response(fail);
    }
    let parsed = match parse_proxy_target_url(&headers, &query_value) {
        Ok(parsed) => parsed,
        Err(err) => return bad_request(&err),
    };
    if is_blocked_proxy_metadata_host(parsed.host_str().unwrap_or(""))
        || is_self_server_target_url(state.port.load(std::sync::atomic::Ordering::Relaxed), &parsed)
    {
        return bad_request("Disallowed target URL");
    }
    let client_ip = crate::httpx::header_remote_addr(&headers);
    let risu_header_raw = headers.get("risu-header").and_then(|v| v.to_str().ok()).map(str::to_string);
    let req_headers: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
        .collect();
    let header = match build_reverse_proxy_headers(&req_headers, risu_header_raw.as_deref(), &client_ip) {
        Ok(header) => header,
        Err(resp) => return resp,
    };
    let timeout_ms = get_request_timeout_ms(headers.get("risu-timeout-ms").and_then(|v| v.to_str().ok()));
    let idle_ms = std::cmp::max(PROXY_IDLE_TIMEOUT_MS, timeout_ms.unwrap_or(0));
    let mut req = state
        .client
        .request(method.clone(), parsed.as_str())
        .timeout(std::time::Duration::from_millis(idle_ms.max(timeout_ms.unwrap_or(idle_ms))));
    for (k, v) in &header {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            req = req.header(name, val);
        }
    }
    if method != Method::GET && method != Method::HEAD {
        if let Ok(bytes) = axum::body::to_bytes(body, 2 * 1024 * 1024 * 1024).await {
            req = req.body(bytes);
        }
    }
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            let message = if let (true, Some(ms)) = (err.is_timeout(), timeout_ms) {
                format!("Proxy request timed out after {ms}ms")
            } else if err.is_timeout() {
                format!("Proxy upstream sent nothing for {idle_ms}ms")
            } else {
                format!("Proxy request failed: {err}")
            };
            let status = if err.is_timeout() { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY };
            return (status, Json(json!({ "error": message }))).into_response();
        }
    };
    relay_response(resp, STRIPPED_RESPONSE_HEADERS, &[("cache-control", "private, no-store")])
}

// ── Hub proxy ────────────────────────────────────────────────────────────────

pub async fn hub_proxy(State(state): State<Arc<AppState>>, method: Method, headers: HeaderMap, uri: Uri, body: Body) -> Response {
    let hub = url::Url::parse(HUB_URL).unwrap();
    let path = uri.path().strip_prefix("/hub-proxy").unwrap_or(uri.path()).to_string();
    let path_and_query = match uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    let external = match hub.join(path_and_query.trim_start_matches('/')) {
        Ok(u) => u,
        Err(_) => return bad_request("Invalid hub path"),
    };
    if external.origin() != hub.origin() {
        return bad_request("Invalid hub path");
    }
    let needs_password = headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("X-Node-Server-Auth");
    if needs_password {
        if let Err(fail) = check_auth(&state, &headers, false) {
            return auth_fail_response(fail);
        }
    }
    let mut req = state.proxy_http.request(method.clone(), external.as_str()).timeout(std::time::Duration::from_secs(60));
    for (k, v) in headers.iter() {
        let lower = k.as_str().to_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "connection" | "content-length" | "x-risu-node-path" | "risu-auth" | "cookie" | "authorization" | "content-encoding" | "transfer-encoding"
        ) {
            continue;
        }
        if let Ok(name) = HeaderName::from_bytes(k.as_str().as_bytes()) {
            req = req.header(name, v.clone());
        }
    }
    req = req.header("origin", hub.origin().ascii_serialization());
    if needs_password {
        let token = match sionyw_access_token(&state).await {
            Ok(token) => token,
            Err(err) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": err }))).into_response(),
        };
        req = req.header("authorization", format!("Bearer {token}"));
    }
    if let Ok(bytes) = axum::body::to_bytes(body, 2 * 1024 * 1024 * 1024).await {
        req = req.body(bytes);
    }
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("Proxy request failed: {err}") }))).into_response(),
    };
    relay_response(
        resp,
        &[
            "content-encoding", "content-length", "transfer-encoding", "set-cookie", "content-security-policy", "content-security-policy-report-only",
        ],
        &[("x-content-type-options", "nosniff"), ("content-security-policy", "default-src 'none'; sandbox")],
    )
}

/// getSionywAccessToken: oauth refresh-token flow, cached in memory.
pub async fn sionyw_access_token(state: &AppState) -> Result<String, String> {
    let path = state.save_dir.join("__sionyw_client_data.json");
    let raw = tokio::fs::read_to_string(&path).await.map_err(|_| "No Sionyw client data found")?;
    let data: Value = serde_json::from_str(&raw).map_err(|_| "No Sionyw client data found")?;
    let refresh = data.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let client_id = data.get("client_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let client_secret = data.get("client_secret").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let resp = state
        .client
        .post("https://account.sionyw.com/account/api/oauth/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
            percent_encoding::utf8_percent_encode(&refresh, percent_encoding::NON_ALPHANUMERIC),
            percent_encoding::utf8_percent_encode(&client_id, percent_encoding::NON_ALPHANUMERIC),
            percent_encoding::utf8_percent_encode(&client_secret, percent_encoding::NON_ALPHANUMERIC),
        ))
        .send()
        .await
        .map_err(|_| "Failed to refresh Sionyw access token")?;
    if !resp.status().is_success() {
        return Err("Failed to refresh Sionyw access token".into());
    }
    let token_data: Value = resp.json().await.map_err(|_| "Failed to refresh Sionyw access token")?;
    let token = token_data.get("access_token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let new_refresh = token_data.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("");
    if !new_refresh.is_empty() && new_refresh != refresh {
        let mut merged = data.as_object().unwrap().clone();
        merged.insert("refresh_token".into(), json!(new_refresh));
        let _ = tokio::fs::write(&path, serde_json::to_vec(&merged).unwrap()).await;
    }
    Ok(token)
}

// ── Proxy stream jobs ────────────────────────────────────────────────────────

pub fn normalize_proxy_stream_timeout_ms(timeout_ms: Option<f64>) -> u64 {
    match timeout_ms {
        Some(v) if v.is_finite() && v > 0.0 => (v.floor() as u64).clamp(1, PROXY_STREAM_MAX_TIMEOUT_MS),
        _ => PROXY_STREAM_DEFAULT_TIMEOUT_MS,
    }
}

pub fn normalize_heartbeat_sec(heartbeat_sec: Option<f64>) -> u64 {
    match heartbeat_sec {
        Some(v) if v.is_finite() => (v.floor() as u64).clamp(PROXY_STREAM_HEARTBEAT_MIN_SEC, PROXY_STREAM_HEARTBEAT_MAX_SEC),
        _ => PROXY_STREAM_DEFAULT_HEARTBEAT_SEC,
    }
}

async fn fanout_job(state: &AppState, job_id: &str, target: String, headers: Value, method: Method, body_base64: String, timeout_ms: u64) {
    use base64::Engine;
    let job = state.proxy_jobs.jobs.lock().await.iter().find(|j| j.id == job_id).cloned();
    let Some(job) = job else { return };
    let emit = |event: Value| {
        let job = job.clone();
        async move {
            let text = serde_json::to_string(&event).unwrap();
            let clients = state.proxy_jobs.clients.lock().await;
            let senders = clients.get(job_id).cloned().unwrap_or_default();
            if senders.is_empty() {
                drop(clients);
                job.events.lock().await.push(text);
            } else {
                for sender in &senders {
                    let _ = sender.send(text.clone());
                }
            }
            job.notify.notify_waiters();
        }
    };
    let header_pairs = normalize_forward_headers(&headers);
    let mut req = state.proxy_http.request(method, &target).timeout(std::time::Duration::from_millis(timeout_ms));
    for (k, v) in &header_pairs {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            req = req.header(name, val);
        }
    }
    if !body_base64.is_empty() {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&body_base64) {
            req = req.body(bytes);
        }
    }
    let resp = req.send().await;
    let resp = match resp {
        Ok(resp) => resp,
        Err(err) => {
            let aborted = state.proxy_jobs.clients.lock().await.get(job_id).map(|s| s.is_empty()).unwrap_or(true);
            let message = if err.is_timeout() && aborted { "Proxy stream job aborted".to_string() } else { format!("{err}") };
            emit(json!({ "type": "error", "status": 504, "message": message })).await;
            finish_job(state, &job).await;
            return;
        }
    };
    let mut filtered = Map::new();
    for (k, v) in resp.headers() {
        let lower = k.as_str().to_lowercase();
        if matches!(lower.as_str(), "content-security-policy" | "content-security-policy-report-only" | "clear-site-data") {
            continue;
        }
        filtered.insert(lower, json!(v.to_str().unwrap_or("")));
    }
    emit(json!({ "type": "upstream_headers", "status": resp.status().as_u16(), "headers": Value::Object(filtered) })).await;
    let mut stream = resp.bytes_stream();
    loop {
        tokio::select! {
            chunk = stream.next() => match chunk {
                Some(Ok(bytes)) if !bytes.is_empty() => {
                    emit(json!({ "type": "chunk", "dataBase64": base64::engine::general_purpose::STANDARD.encode(&bytes) })).await;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            },
            _ = done_signal(state, &job) => break,
        }
    }
    emit(json!({ "type": "done" })).await;
    finish_job(state, &job).await;
}

async fn done_signal(state: &AppState, job: &ProxyJob) {
    // Fires when the job is cancelled (DELETE /proxy-stream-jobs/:id).
    let handle = state.proxy_jobs.clients.lock().await.get(&job.id).map(|_| job.notify.clone());
    if let Some(notify) = handle {
        loop {
            notify.notified().await;
        }
    }
    std::future::pending::<()>().await;
}

async fn finish_job(state: &AppState, job: &ProxyJob) {
    job.state.store(1, std::sync::atomic::Ordering::Relaxed);
    job.done.notify_waiters();
    state.proxy_jobs.jobs.lock().await.retain(|j| j.id != job.id || j.state.load(std::sync::atomic::Ordering::Relaxed) == 0);
}

pub async fn create_proxy_stream_job_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Json<Value>,
) -> Response {
    if let Err(fail) = check_auth(&state, &headers, false) {
        return auth_fail_response(fail);
    }
    let raw_url = body.get("url").and_then(|u| u.as_str()).unwrap_or("");
    let Some(url) = sanitize_target_url(raw_url) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid target URL. Only local/private network http(s) endpoints are allowed." }))).into_response();
    };
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("POST").to_uppercase();
    if !["POST", "GET", "PUT", "DELETE", "PATCH"].contains(&method.as_str()) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid method" }))).into_response();
    }
    let body_base64 = body.get("bodyBase64").and_then(|b| b.as_str()).unwrap_or("").to_string();
    if body_base64.len() > PROXY_STREAM_MAX_BODY_BASE64_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "Request body too large" }))).into_response();
    }
    let job = {
        let mut jobs = state.proxy_jobs.jobs.lock().await;
        let running = jobs.iter().filter(|j| j.state.load(std::sync::atomic::Ordering::Relaxed) == 0).count();
        if running >= PROXY_STREAM_MAX_ACTIVE_JOBS {
            return (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": "Too many active stream jobs. Retry shortly." }))).into_response();
        }
        let heartbeat_sec = normalize_heartbeat_sec(body.get("heartbeatSec").and_then(|h| h.as_f64()));
        let timeout_ms = normalize_proxy_stream_timeout_ms(body.get("timeoutMs").and_then(|h| h.as_f64()));
        let job_id = uuid::Uuid::new_v4().to_string();
        let job_id_for_run = job_id.clone();
        let state_for_run = state.clone();
        let fwd_headers = body.get("headers").cloned().unwrap_or(json!({}));
        let url_for_run = url.clone();
        let method_for_run = method.clone();
        let handle = tokio::spawn(async move {
            fanout_job(&state_for_run, &job_id_for_run, url_for_run, fwd_headers, Method::from_bytes(method_for_run.as_bytes()).unwrap_or(Method::POST), body_base64, timeout_ms).await;
        });
        let job = Arc::new(ProxyJob {
            id: job_id,
            target: url,
            kind: method,
            created_at: now_ms(),
            state: std::sync::atomic::AtomicU8::new(0),
            bytes: std::sync::atomic::AtomicU64::new(0),
            notify: Arc::new(tokio::sync::Notify::new()),
            abort: tokio::sync::Mutex::new(Some(handle.abort_handle())),
            events: tokio::sync::Mutex::new(Vec::new()),
            done: Arc::new(tokio::sync::Notify::new()),
        });
        jobs.push(job.clone());
        (job, heartbeat_sec)
    };
    Json(json!({ "jobId": job.0.id, "heartbeatSec": job.1 })).into_response()
}

pub async fn delete_proxy_stream_job(State(state): State<Arc<AppState>>, axum::extract::Path(job_id): axum::extract::Path<String>) -> Json<Value> {
    let job = state.proxy_jobs.jobs.lock().await.iter().find(|j| j.id == job_id).cloned();
    if let Some(job) = job {
        if let Some(handle) = job.abort.lock().await.as_ref() {
            handle.abort();
        }
        state.proxy_jobs.jobs.lock().await.retain(|j| j.id != job_id);
    }
    Json(json!({ "success": true }))
}

pub async fn proxy_stream_ws(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade, headers: HeaderMap, query: axum::extract::RawQuery, axum::extract::Path(job_id): axum::extract::Path<String>) -> Response {
    if !is_same_host_ws_request(&headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Forbidden origin" }))).into_response();
    }
    let auth = auth_header(&headers).unwrap_or_else(|| crate::httpx::query_param_of(&query, "risu-auth").unwrap_or_default());
    let mut auth_headers = headers.clone();
    if let Some(auth) = auth_header(&auth_headers).or_else(|| (auth.as_str() != "").then_some(auth)) {
        auth_headers.insert("risu-auth", HeaderValue::from_str(&auth).unwrap());
    }
    if let Err(fail) = check_auth(&state, &auth_headers, false) {
        return auth_fail_response(fail);
    }
    let job = state.proxy_jobs.jobs.lock().await.iter().find(|j| j.id == job_id).cloned();
    let Some(job) = job else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response();
    };
    ws.on_upgrade(move |socket| async move {
        let (sink, mut stream) = socket.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        state.proxy_jobs.clients.lock().await.entry(job_id.clone()).or_default().push(tx.clone());
        let accepted = serde_json::to_string(&json!({ "type": "job_accepted", "jobId": job_id })).unwrap();
        let pending = std::mem::take(&mut *job.events.lock().await);
        let heartbeat = std::time::Duration::from_secs(normalize_heartbeat_sec(None));
        let mut sink = sink;
        if sink.send(axum::extract::ws::Message::Text(accepted.into())).await.is_err() {
            return;
        }
        for event in pending {
            if sink.send(axum::extract::ws::Message::Text(event.into())).await.is_err() {
                return;
            }
        }
        let mut tick = tokio::time::interval(heartbeat);
        let notify = job.notify.clone();
        'outer: loop {
            tokio::select! {
                event = rx.recv() => match event {
                    Some(event) => { if !event.is_empty() && sink.send(axum::extract::ws::Message::Text(event.into())).await.is_err() { break 'outer; } }
                    _ => break 'outer,
                },
                _ = notify.notified() => {
                    let drained = std::mem::take(&mut *job.events.lock().await);
                    for event in drained {
                        if sink.send(axum::extract::ws::Message::Text(event.into())).await.is_err() {
                            break 'outer;
                        }
                    }
                    let _ = sink.send(axum::extract::ws::Message::Text(serde_json::to_string(&json!({ "type": "ping", "ts": now_ms() })).unwrap().into())).await;
                }
                _ = tick.tick() => {
                    if sink.send(axum::extract::ws::Message::Text(serde_json::to_string(&json!({ "type": "ping", "ts": now_ms() })).unwrap().into())).await.is_err() {
                        break 'outer;
                    }
                }
                msg = stream.next() => if matches!(msg, Some(Ok(axum::extract::ws::Message::Close(_))) | None) {
                    break 'outer;
                }
            }
        }
        state.proxy_jobs.clients.lock().await.entry(job_id.clone()).or_default().retain(|c| c.send(String::new()).is_ok());
    })
}

pub async fn gc_proxy_stream_jobs(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
    loop {
        tick.tick().await;
        let mut jobs = state.proxy_jobs.jobs.lock().await;
        jobs.retain(|j| j.state.load(std::sync::atomic::Ordering::Relaxed) == 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_rules() {
        assert!(is_private_ipv4_host("10.1.2.3"));
        assert!(is_private_ipv4_host("172.31.0.1"));
        assert!(!is_private_ipv4_host("172.32.0.1"));
        assert!(!is_private_ipv4_host("169.254.169.254"));
        assert!(is_local_network_host("localhost"));
        assert!(is_local_network_host("litellm"));
        assert!(is_local_network_host("192.168.1.5"));
        assert!(is_local_network_host("fd00::1"));
        assert!(!is_local_network_host("example.com"));
        assert!(sanitize_target_url("http://192.168.1.2:1234/x").is_some());
        assert!(sanitize_target_url("https://example.com").is_none());
        assert!(is_blocked_proxy_metadata_host("169.254.169.254"));
        assert!(is_allowed_server_register_host("a.risuai.xyz"));
        assert!(is_self_server_target_url(16177, &url::Url::parse("http://localhost:16177").unwrap()));
    }

    #[test]
    fn forward_headers_strip() {
        let input = json!({ "risu-auth": "x", "accept": "*/*", "Content-Type": "t" });
        let out = normalize_forward_headers(&input);
        assert_eq!(out.len(), 2);
        assert!(out.iter().any(|(k, v)| k == "accept" && v == "*/*"));
    }

    #[test]
    fn timeout_bounds() {
        assert_eq!(normalize_proxy_stream_timeout_ms(None), PROXY_STREAM_DEFAULT_TIMEOUT_MS);
        assert_eq!(normalize_proxy_stream_timeout_ms(Some(1e12)), PROXY_STREAM_MAX_TIMEOUT_MS);
        assert_eq!(normalize_heartbeat_sec(Some(1.0)), PROXY_STREAM_HEARTBEAT_MIN_SEC);
        assert_eq!(normalize_heartbeat_sec(Some(999.0)), PROXY_STREAM_HEARTBEAT_MAX_SEC);
    }

    #[test]
    fn ws_same_host_origin_gate() {
        let mut h = HeaderMap::new();
        assert!(is_same_host_ws_request(&h)); // non-browser client without Origin
        h.insert("host", HeaderValue::from_static("127.0.0.1:16177"));
        h.insert("origin", HeaderValue::from_static("http://127.0.0.1:16177"));
        assert!(is_same_host_ws_request(&h));
        h.insert("origin", HeaderValue::from_static("http://evil.example:16177"));
        assert!(!is_same_host_ws_request(&h));
        h.insert("origin", HeaderValue::from_static("http://127.0.0.1:16177"));
        h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!is_same_host_ws_request(&h));
    }
}