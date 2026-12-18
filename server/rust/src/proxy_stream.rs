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
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub const HUB_URL: &str = "https://sv.risuai.xyz";
pub const PROXY_IDLE_TIMEOUT_MS: u64 = 600_000;
pub const PROXY_MAX_REDIRECTS: usize = 5;
pub const PROXY_STREAM_DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub const PROXY_STREAM_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const PROXY_STREAM_DEFAULT_HEARTBEAT_SEC: u64 = 15;
pub const PROXY_STREAM_HEARTBEAT_MIN_SEC: u64 = 5;
pub const PROXY_STREAM_HEARTBEAT_MAX_SEC: u64 = 60;
pub const PROXY_STREAM_MAX_ACTIVE_JOBS: usize = 64;
pub const PROXY_STREAM_MAX_BODY_BASE64_BYTES: usize = 8 * 1024 * 1024;

const FORWARD_HEADER_STRIP_LIST: &[&str] = &[
    "risu-auth", "risu-timeout-ms", "risu-url", "risu-header", "risu-location", "risu-redirect",
    "cookie", "host", "connection", "content-length", "transfer-encoding", "keep-alive",
    "proxy-connection", "te", "trailer", "upgrade", "proxy-authenticate", "proxy-authorization",
];

/// Only representation and negotiation headers carry over across cross-origin redirects.
/// Providers can name their credential headers arbitrarily.
const CROSS_ORIGIN_FORWARD_HEADERS: &[&str] = &[
    "accept", "accept-encoding", "accept-language", "user-agent", "range",
    "content-type", "content-encoding", "content-language",
];

const BODY_RELATED_HEADERS: &[&str] = &[
    "content-length", "content-type", "content-encoding", "content-language", "content-location",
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
    crate::auth::is_same_host_browser_request(headers, None)
}

// ── Forward headers ──────────────────────────────────────────────────────────

pub fn normalize_forward_headers_opts(input: &Value, cross_origin: bool) -> Vec<(String, String)> {
    let Some(map) = input.as_object() else { return Vec::new() };
    map.iter()
        .filter(|(_, v)| v.is_string())
        .filter(|(k, _)| {
            let lower = k.to_ascii_lowercase();
            !FORWARD_HEADER_STRIP_LIST.contains(&lower.as_str())
                && (!cross_origin || CROSS_ORIGIN_FORWARD_HEADERS.contains(&lower.as_str()))
        })
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect()
}

pub fn normalize_forward_headers(input: &Value) -> Vec<(String, String)> {
    normalize_forward_headers_opts(input, false)
}

fn filter_headers_cross_origin(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| {
            let lower = k.to_ascii_lowercase();
            !FORWARD_HEADER_STRIP_LIST.contains(&lower.as_str())
                && CROSS_ORIGIN_FORWARD_HEADERS.contains(&lower.as_str())
        })
        .cloned()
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

// ── Target URL & SSRF IP/DNS rules ───────────────────────────────────────────

pub fn normalize_target_host(hostname: &str) -> String {
    hostname
        .trim()
        .to_ascii_lowercase()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split('%')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_string()
}

/// Parse an IP literal (standard IPv4/IPv6 as well as WHATWG obfuscated IPv4
/// forms such as decimal `2130706433`, hex `0x7f000001`, octal `0177.0.0.1`,
/// or shorthand `127.1`).
pub fn parse_ip_literal(hostname: &str) -> Option<IpAddr> {
    let normalized = normalize_target_host(hostname);
    if normalized.is_empty() {
        return None;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return Some(ip);
    }
    if normalized.contains(':') {
        if let Ok(url::Host::Ipv6(v6)) = url::Host::parse(&format!("[{normalized}]")) {
            return Some(IpAddr::V6(v6));
        }
    } else if let Ok(url::Host::Ipv4(v4)) = url::Host::parse(&normalized) {
        return Some(IpAddr::V4(v4));
    }
    None
}

/// Extract an embedded IPv4 address from IPv6 translation/mapping prefixes
/// (mirrors server/node/utils.cjs `extractEmbeddedIpv4FromIpv6`).
pub fn extract_embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = v6.segments();
    let tail = Ipv4Addr::new(
        (s[6] >> 8) as u8,
        (s[6] & 0xff) as u8,
        (s[7] >> 8) as u8,
        (s[7] & 0xff) as u8,
    );
    // ::ffff:0:0/96 (IPv4-mapped)
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0xffff {
        return Some(tail);
    }
    // ::ffff:0:0:0/96 (IPv4-translated, RFC 2765)
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff && s[5] == 0 {
        return Some(tail);
    }
    // ::/96 (deprecated IPv4-compatible, excluding :: and ::1)
    if s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 && !(s[6] == 0 && (s[7] == 0 || s[7] == 1)) {
        return Some(tail);
    }
    // 64:ff9b::/96 (RFC 6052 NAT64 well-known prefix)
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        return Some(tail);
    }
    // 64:ff9b:1::/48 (RFC 8215 local-use NAT64)
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001 {
        return Some(tail);
    }
    // 2002::/16 (6to4)
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::new(
            (s[1] >> 8) as u8,
            (s[1] & 0xff) as u8,
            (s[2] >> 8) as u8,
            (s[2] & 0xff) as u8,
        ));
    }
    None
}

fn is_always_blocked_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, d] = v4.octets();
    // 169.254.0.0/16 (link-local & AWS/GCP/Azure/Oracle IMDS 169.254.169.254, ECS 169.254.170.2)
    if a == 169 && b == 254 {
        return true;
    }
    // 100.100.100.200 (Alibaba Cloud IMDS)
    a == 100 && b == 100 && c == 100 && d == 200
}

/// Cloud metadata and link-local IPs that are ALWAYS blocked, regardless of
/// `localNetworkMode` or `allow_private_origins`.
pub fn is_always_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_always_blocked_v4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            // fe80::/10 (IPv6 link-local)
            if (s[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            // fd00:ec2::/32 (AWS EC2 IPv6 IMDS fd00:ec2::254 & EC2 internal services)
            if s[0] == 0xfd00 && s[1] == 0x0ec2 {
                return true;
            }
            extract_embedded_ipv4(v6).is_some_and(is_always_blocked_v4)
        }
    }
}

pub fn is_blocked_proxy_metadata_host(hostname: &str) -> bool {
    let h = normalize_target_host(hostname);
    if h.is_empty() {
        return true;
    }
    if h == "metadata.google.internal"
        || h.ends_with(".metadata.google.internal")
        || h == "metadata.goog"
        || h.ends_with(".metadata.goog")
        || h == "instance-data"
        || h == "instance-data.ec2.internal"
        || h.ends_with(".instance-data.ec2.internal")
    {
        return true;
    }
    parse_ip_literal(&h).is_some_and(is_always_blocked_ip)
}

fn is_private_or_loopback_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _d] = v4.octets();
    a == 0                                      // 0.0.0.0/8 (unspecified / "this network")
        || a == 10                              // 10.0.0.0/8 (RFC 1918)
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 (CGNAT)
        || a == 127                             // 127.0.0.0/8 (loopback)
        || (a == 169 && b == 254)               // 169.254.0.0/16 (link-local)
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12 (RFC 1918)
        || (a == 192 && b == 0 && c == 0)       // 192.0.0.0/24 (IETF protocol assignments)
        || (a == 192 && b == 168)               // 192.168.0.0/16 (RFC 1918)
        || (a == 198 && (b == 18 || b == 19))   // 198.18.0.0/15 (benchmarking)
        || a >= 224                             // 224.0.0.0/4 multicast, 240.0.0.0/4 reserved, 255.255.255.255
}

/// Returns true for loopback, RFC1918 private, CGNAT, link-local, ULA,
/// unspecified, multicast/reserved, and IPv6 addresses embedding those ranges.
pub fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_loopback_v4(v4),
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_loopback() {
                return true;
            }
            let s = v6.segments();
            // fc00::/7 (ULA)
            if (s[0] & 0xfe00) == 0xfc00 {
                return true;
            }
            // fe80::/10 (link-local)
            if (s[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            // fec0::/10 (deprecated site-local)
            if (s[0] & 0xffc0) == 0xfec0 {
                return true;
            }
            // ff00::/8 (multicast)
            if (s[0] & 0xff00) == 0xff00 {
                return true;
            }
            // 100::/64 (discard-only, RFC 6666)
            if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
                return true;
            }
            extract_embedded_ipv4(v6).is_some_and(is_private_or_loopback_v4)
        }
    }
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || extract_embedded_ipv4(v6).is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
    }
}

pub fn is_loopback_hostname(hostname: &str) -> bool {
    let h = normalize_target_host(hostname);
    h == "localhost" || h.ends_with(".localhost")
}

pub fn is_local_hostname(hostname: &str) -> bool {
    let h = normalize_target_host(hostname);
    h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h == "local"
        || h.ends_with(".local")
        || !h.contains('.')
}

fn is_local_private_ipv4_addr(v4: Ipv4Addr) -> bool {
    let [a, b, _c, _d] = v4.octets();
    if is_always_blocked_v4(v4) {
        return false;
    }
    a == 10
        || a == 127
        || a == 0
        || (a == 192 && b == 168)
        || (a == 172 && (16..=31).contains(&b))
}

pub fn is_private_ipv4_host(hostname: &str) -> bool {
    matches!(parse_ip_literal(hostname), Some(IpAddr::V4(v4)) if is_local_private_ipv4_addr(v4))
}

/// Used for `/proxy-stream-jobs` which is strictly for local/private LAN or
/// loopback endpoints. Always rejects cloud metadata & link-local addresses.
pub fn is_local_network_host(hostname: &str) -> bool {
    if hostname.trim().is_empty() || is_blocked_proxy_metadata_host(hostname) {
        return false;
    }
    let host = normalize_target_host(hostname);
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    if let Some(ip) = parse_ip_literal(&host) {
        return match ip {
            IpAddr::V4(v4) => is_local_private_ipv4_addr(v4),
            IpAddr::V6(v6) => {
                if is_always_blocked_ip(IpAddr::V6(v6)) {
                    return false;
                }
                let s = v6.segments();
                v6.is_loopback()
                    || (s[0] & 0xfe00) == 0xfc00
                    || extract_embedded_ipv4(v6).is_some_and(is_local_private_ipv4_addr)
            }
        };
    }
    !host.is_empty()
        && !host.contains('.')
        && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn sanitize_target_url(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let parsed = url::Url::parse(raw.trim()).ok()?;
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

pub fn is_allowed_server_register_host(hostname: &str) -> bool {
    let h = normalize_target_host(hostname);
    h == "sv.risuai.xyz" || h == "risuai.xyz" || h == "sionyw.com" || h.ends_with(".risuai.xyz") || h.ends_with(".sionyw.com")
}

fn canonical_local_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn collect_local_interface_ips() -> HashSet<IpAddr> {
    if_addrs::get_if_addrs()
        .map(|addrs| addrs.into_iter().map(|a| canonical_local_ip(a.ip())).collect())
        .unwrap_or_default()
}

pub fn is_self_server_target_url(port: u16, parsed: &url::Url) -> bool {
    let target_port = parsed.port_or_known_default().unwrap_or(0);
    if port == 0 || target_port != port {
        return false;
    }
    let raw_host = parsed.host_str().unwrap_or("");
    if is_loopback_hostname(raw_host) {
        return true;
    }
    if let Some(ip) = parse_ip_literal(raw_host) {
        if is_loopback_ip(ip) {
            return true;
        }
        return collect_local_interface_ips().contains(&canonical_local_ip(ip));
    }
    false
}

/// Canonical `scheme://host:port` origin matching server/node/utils.cjs
/// `canonicalOriginFromUrl`. Rejects trailing-dot hostnames unless
/// `allow_trailing_dot` is true.
pub fn canonical_origin_from_url(parsed: &url::Url, allow_trailing_dot: bool) -> Option<String> {
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let raw_host = parsed.host_str()?;
    let raw_no_brackets = raw_host
        .trim()
        .to_ascii_lowercase()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if !allow_trailing_dot && raw_no_brackets.ends_with('.') {
        return None;
    }
    let norm = normalize_target_host(raw_host);
    if norm.is_empty() {
        return None;
    }
    let host_canon = match parse_ip_literal(&norm) {
        Some(ip) => ip.to_string(),
        None => norm,
    };
    let port = parsed.port_or_known_default()?;
    let host_part = if host_canon.contains(':') {
        format!("[{host_canon}]")
    } else {
        host_canon
    };
    Some(format!("{scheme}://{host_part}:{port}"))
}

/// Extract trusted local/private origins from a persisted database document
/// when `localNetworkMode === true` (mirrors server/node/utils.cjs
/// `extractConfiguredLocalOrigins`).
pub fn extract_configured_local_origins(db: &Value, exclude_port: u16) -> HashSet<String> {
    fn push_str<'a>(out: &mut Vec<&'a str>, v: Option<&'a Value>) {
        if let Some(s) = v.and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            out.push(s);
        }
    }

    let mut origins = HashSet::new();
    if db.get("localNetworkMode") != Some(&Value::Bool(true)) {
        return origins;
    }
    let mut candidates: Vec<&str> = Vec::new();

    for key in [
        "forceReplaceUrl",
        "forceReplaceUrl2",
        "ollamaURL",
        "koboldURL",
        "textgenWebUIBlockingURL",
        "webUiUrl",
        "comfyUiUrl",
        "voicevoxUrl",
    ] {
        push_str(&mut candidates, db.get(key));
    }
    push_str(&mut candidates, db.get("hypaCustomSettings").and_then(|o| o.get("url")));
    push_str(&mut candidates, db.get("openaiCompatImage").and_then(|o| o.get("url")));
    push_str(&mut candidates, db.get("deeplXOptions").and_then(|o| o.get("url")));
    push_str(&mut candidates, db.get("oaiTTSConfig").and_then(|o| o.get("baseURL")));

    if let Some(arr) = db.get("customModels").and_then(|v| v.as_array()) {
        for model in arr {
            push_str(&mut candidates, model.get("url"));
        }
    }
    if let Some(arr) = db.get("modelPresets").and_then(|v| v.as_array()) {
        for preset in arr {
            push_str(&mut candidates, preset.get("profileSnapshot").and_then(|s| s.get("endpoint")).and_then(|e| e.get("url")));
            push_str(&mut candidates, preset.get("userValues").and_then(|u| u.get("endpointUrl")));
            if let (Some(schema), Some(user_values)) = (
                preset.get("profileSnapshot").and_then(|s| s.get("schema")).and_then(|s| s.as_array()),
                preset.get("userValues").and_then(|u| u.as_object()),
            ) {
                for field in schema {
                    let is_endpoint = field.get("mapsTo").and_then(|m| m.get("target")).and_then(|v| v.as_str()) == Some("custom")
                        && field.get("mapsTo").and_then(|m| m.get("path")).and_then(|v| v.as_str()) == Some("endpointUrl");
                    if is_endpoint {
                        if let Some(key) = field.get("key").and_then(|v| v.as_str()) {
                            push_str(&mut candidates, user_values.get(key));
                        }
                    }
                }
            }
        }
    }
    if let Some(arr) = db.get("botPresets").and_then(|v| v.as_array()) {
        for preset in arr {
            for key in ["forceReplaceUrl", "forceReplaceUrl2", "koboldURL", "textgenWebUIBlockingURL"] {
                push_str(&mut candidates, preset.get(key));
            }
        }
    }

    for candidate in candidates {
        let Ok(parsed) = url::Url::parse(candidate) else { continue };
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            continue;
        }
        let Some(host) = parsed.host_str() else { continue };
        if is_blocked_proxy_metadata_host(host) {
            continue;
        }
        let Some(origin) = canonical_origin_from_url(&parsed, false) else { continue };
        if exclude_port != 0
            && parsed.port_or_known_default() == Some(exclude_port)
            && (is_loopback_hostname(host) || parse_ip_literal(host).is_some_and(is_loopback_ip))
        {
            continue;
        }
        origins.insert(origin);
    }

    origins
}

pub fn get_trusted_local_network_origins(state: &AppState) -> HashSet<String> {
    let Some(db) = crate::routes::db_cache_view(state) else {
        return HashSet::new();
    };
    extract_configured_local_origins(&db, state.port.load(Ordering::Relaxed))
}

#[derive(Debug, Clone)]
pub struct ValidatedOutboundTarget {
    pub url: url::Url,
    pub host_for_resolve: String,
    pub normalized_host: String,
    pub port: u16,
    pub addrs: Vec<SocketAddr>,
    pub is_literal_ip: bool,
}

#[derive(Debug, Clone)]
pub struct SsrfError {
    pub status: StatusCode,
    pub message: String,
}

impl SsrfError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }
}

#[derive(Debug)]
pub enum SafeUpstreamError {
    Ssrf(SsrfError),
    Request(reqwest::Error),
}

pub struct SafeUpstreamRequest<'a> {
    pub target: ValidatedOutboundTarget,
    pub method: Method,
    pub headers: Vec<(String, String)>,
    pub body: Option<bytes::Bytes>,
    pub timeout: std::time::Duration,
    pub max_redirects: usize,
    pub reject_redirects: bool,
    pub allow_private_origins: Option<&'a HashSet<String>>,
    pub exclude_port: u16,
}

async fn default_dns_lookup(host: String, port: u16) -> Result<Vec<IpAddr>, std::io::Error> {
    let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
    Ok(addrs.map(|sa| sa.ip()).collect())
}

pub async fn validate_outbound_target_url_with<F, Fut, L>(
    raw_url: &str,
    allow_private_origins: Option<&HashSet<String>>,
    exclude_port: u16,
    status_code: StatusCode,
    error_message: &str,
    lookup: F,
    local_addrs_fn: L,
) -> Result<ValidatedOutboundTarget, SsrfError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = Result<Vec<IpAddr>, std::io::Error>>,
    L: FnOnce() -> HashSet<IpAddr>,
{
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(SsrfError::new(status_code, "Invalid target URL"));
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| SsrfError::new(status_code, "Invalid target URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(SsrfError::new(status_code, "Invalid target URL"));
    }
    let raw_host = parsed.host_str().unwrap_or("");
    let normalized_host = normalize_target_host(raw_host);
    if normalized_host.is_empty() {
        return Err(SsrfError::new(status_code, "Invalid target URL"));
    }
    // Cloud metadata hosts/IPs and link-local addresses are ALWAYS blocked.
    if is_blocked_proxy_metadata_host(raw_host) {
        return Err(SsrfError::new(status_code, error_message));
    }

    let origin = canonical_origin_from_url(&parsed, false);
    let allow_private = origin
        .as_ref()
        .is_some_and(|o| allow_private_origins.is_some_and(|set| set.contains(o)));
    let port = parsed
        .port_or_known_default()
        .filter(|&p| p > 0)
        .ok_or_else(|| SsrfError::new(status_code, "Invalid target URL"))?;

    let mut local_ips_cache: Option<HashSet<IpAddr>> = None;
    let mut local_addrs_provider = Some(local_addrs_fn);
    let mut is_self_ip = |ip: IpAddr| -> bool {
        if exclude_port == 0 || port != exclude_port {
            return false;
        }
        if is_loopback_ip(ip) {
            return true;
        }
        let ips = local_ips_cache.get_or_insert_with(|| {
            local_addrs_provider
                .take()
                .map(|f| f())
                .unwrap_or_default()
                .into_iter()
                .map(canonical_local_ip)
                .collect()
        });
        ips.contains(&canonical_local_ip(ip))
    };

    let host_for_resolve = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let is_url_literal_ip = matches!(parsed.host(), Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)));

    if let Some(ip) = parse_ip_literal(raw_host) {
        if is_always_blocked_ip(ip) || is_self_ip(ip) || (!allow_private && is_private_or_loopback_ip(ip)) {
            return Err(SsrfError::new(status_code, error_message));
        }
        return Ok(ValidatedOutboundTarget {
            url: parsed,
            host_for_resolve,
            normalized_host,
            port,
            addrs: vec![SocketAddr::new(ip, port)],
            is_literal_ip: is_url_literal_ip,
        });
    }

    if !allow_private && is_local_hostname(raw_host) {
        return Err(SsrfError::new(status_code, error_message));
    }

    let resolved = lookup(normalized_host.clone(), port)
        .await
        .map_err(|_| SsrfError::new(StatusCode::BAD_GATEWAY, "Failed to resolve target host"))?;
    if resolved.is_empty() {
        return Err(SsrfError::new(status_code, error_message));
    }

    let mut validated_addrs = Vec::with_capacity(resolved.len());
    for ip in resolved {
        if is_always_blocked_ip(ip) || is_self_ip(ip) || (!allow_private && is_private_or_loopback_ip(ip)) {
            return Err(SsrfError::new(status_code, error_message));
        }
        validated_addrs.push(SocketAddr::new(ip, port));
    }

    Ok(ValidatedOutboundTarget {
        url: parsed,
        host_for_resolve,
        normalized_host,
        port,
        addrs: validated_addrs,
        is_literal_ip: false,
    })
}

pub async fn validate_outbound_target_url(
    raw_url: &str,
    allow_private_origins: Option<&HashSet<String>>,
    exclude_port: u16,
    status_code: StatusCode,
    error_message: &str,
) -> Result<ValidatedOutboundTarget, SsrfError> {
    validate_outbound_target_url_with(
        raw_url,
        allow_private_origins,
        exclude_port,
        status_code,
        error_message,
        default_dns_lookup,
        collect_local_interface_ips,
    )
    .await
}

const PINNED_CLIENT_CACHE_MAX_ENTRIES: usize = 64;
const PINNED_CLIENT_CACHE_TTL: Duration = Duration::from_secs(30);
const PINNED_CLIENT_POOL_MAX_IDLE_PER_HOST: usize = 8;
const PROXY_ENV_KEYS: [&str; 8] = [
    "HTTP_PROXY", "http_proxy",
    "HTTPS_PROXY", "https_proxy",
    "ALL_PROXY", "all_proxy",
    "NO_PROXY", "no_proxy",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PinnedClientKey {
    runtime_id: Option<tokio::runtime::Id>,
    host_for_resolve: String,
    normalized_host: String,
    addrs: Vec<SocketAddr>,
    proxy_env: [Option<String>; 8],
}

impl PinnedClientKey {
    fn from_target(target: &ValidatedOutboundTarget) -> Self {
        Self::from_target_with_proxy_env(target, PROXY_ENV_KEYS.map(|k| std::env::var(k).ok()))
    }

    fn from_target_with_proxy_env(target: &ValidatedOutboundTarget, proxy_env: [Option<String>; 8]) -> Self {
        let mut addrs = target.addrs.clone();
        addrs.sort();
        addrs.dedup();
        Self {
            runtime_id: tokio::runtime::Handle::try_current().ok().map(|h| h.id()),
            host_for_resolve: target.host_for_resolve.to_ascii_lowercase(),
            normalized_host: target.normalized_host.clone(),
            addrs,
            proxy_env,
        }
    }
}

struct PinnedClientEntry {
    client: reqwest::Client,
    created_at: Instant,
    last_used_at: Instant,
}

struct PinnedClientCache {
    entries: HashMap<PinnedClientKey, PinnedClientEntry>,
    max_entries: usize,
    ttl: Duration,
}

impl PinnedClientCache {
    fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
            ttl,
        }
    }

    fn is_expired(&self, entry: &PinnedClientEntry, now: Instant) -> bool {
        now.saturating_duration_since(entry.created_at) >= self.ttl
    }

    fn prune_expired(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.created_at) < ttl);
    }

    fn get_at(&mut self, key: &PinnedClientKey, now: Instant) -> Option<reqwest::Client> {
        let expired = self.entries.get(key).is_some_and(|e| self.is_expired(e, now));
        if expired {
            self.entries.remove(key);
            return None;
        }
        let entry = self.entries.get_mut(key)?;
        entry.last_used_at = now;
        Some(entry.client.clone())
    }

    fn insert_at(&mut self, key: PinnedClientKey, client: reqwest::Client, now: Instant) -> reqwest::Client {
        self.prune_expired(now);
        if self.max_entries == 0 {
            return client;
        }
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.last_used_at = now;
            return existing.client.clone();
        }
        while self.entries.len() >= self.max_entries {
            let Some(lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&lru_key);
        }
        self.entries.insert(
            key,
            PinnedClientEntry {
                client: client.clone(),
                created_at: now,
                last_used_at: now,
            },
        );
        client
    }
}

fn pinned_client_cache() -> &'static Mutex<PinnedClientCache> {
    static CACHE: OnceLock<Mutex<PinnedClientCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(PinnedClientCache::new(PINNED_CLIENT_CACHE_MAX_ENTRIES, PINNED_CLIENT_CACHE_TTL))
    })
}

fn build_fresh_pinned_client(key: &PinnedClientKey) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Some(PINNED_CLIENT_CACHE_TTL))
        .pool_max_idle_per_host(PINNED_CLIENT_POOL_MAX_IDLE_PER_HOST)
        .resolve_to_addrs(&key.host_for_resolve, &key.addrs);
    if key.normalized_host != key.host_for_resolve {
        builder = builder.resolve_to_addrs(&key.normalized_host, &key.addrs);
    }
    builder.build()
}

fn get_or_build_pinned_client_in<F>(
    cache: &Mutex<PinnedClientCache>,
    key: PinnedClientKey,
    build_fn: F,
) -> Result<reqwest::Client, reqwest::Error>
where
    F: FnOnce(&PinnedClientKey) -> Result<reqwest::Client, reqwest::Error>,
{
    {
        let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = guard.get_at(&key, Instant::now()) {
            return Ok(client);
        }
    }
    // Build outside the mutex so TLS root store initialization does not stall concurrent callers.
    let built = build_fn(&key)?;
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(guard.insert_at(key, built, Instant::now()))
}

fn build_pinned_client(state: &AppState, target: &ValidatedOutboundTarget) -> Result<reqwest::Client, reqwest::Error> {
    if target.is_literal_ip {
        return Ok(state.proxy_http.clone());
    }
    let key = PinnedClientKey::from_target(target);
    get_or_build_pinned_client_in(pinned_client_cache(), key, build_fresh_pinned_client)
}

/// Send an outbound HTTP/HTTPS request using pre-validated, DNS-pinned IPs with
/// optional bounded, per-hop SSRF-validated redirect handling.
pub async fn send_safe_upstream_request(
    state: &AppState,
    req_spec: SafeUpstreamRequest<'_>,
) -> Result<reqwest::Response, SafeUpstreamError> {
    let mut current_target = req_spec.target;
    let mut current_method = req_spec.method;
    let mut current_headers = req_spec.headers;
    let mut current_body = req_spec.body;

    for hop in 0.. {
        let client = build_pinned_client(state, &current_target).map_err(SafeUpstreamError::Request)?;
        let mut req = client
            .request(current_method.clone(), current_target.url.as_str())
            .timeout(req_spec.timeout);
        for (k, v) in &current_headers {
            if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                req = req.header(name, val);
            }
        }
        if current_method != Method::GET && current_method != Method::HEAD {
            if let Some(body) = current_body.clone() {
                req = req.body(body);
            }
        }
        let resp = req.send().await.map_err(SafeUpstreamError::Request)?;
        let status_u16 = resp.status().as_u16();
        let is_redirect = matches!(status_u16, 301 | 302 | 303 | 307 | 308);

        if req_spec.reject_redirects && is_redirect {
            return Err(SafeUpstreamError::Ssrf(SsrfError::new(
                StatusCode::BAD_GATEWAY,
                "Upstream redirects are disabled for this request",
            )));
        }

        if req_spec.max_redirects > 0 && is_redirect {
            if let Some(location) = resp
                .headers()
                .get(axum::http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if hop >= req_spec.max_redirects {
                    return Err(SafeUpstreamError::Ssrf(SsrfError::new(
                        StatusCode::BAD_GATEWAY,
                        format!("Too many redirects (limit: {})", req_spec.max_redirects),
                    )));
                }
                let next_url = current_target.url.join(location).map_err(|_| {
                    SafeUpstreamError::Ssrf(SsrfError::new(StatusCode::BAD_GATEWAY, "Invalid redirect location"))
                })?;

                if next_url.origin() != current_target.url.origin() {
                    current_headers = filter_headers_cross_origin(&current_headers);
                }
                current_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("host"));

                if (status_u16 == 303 && current_method != Method::GET && current_method != Method::HEAD)
                    || ((status_u16 == 301 || status_u16 == 302) && current_method == Method::POST)
                {
                    current_method = Method::GET;
                    current_body = None;
                    current_headers.retain(|(k, _)| !BODY_RELATED_HEADERS.contains(&k.to_ascii_lowercase().as_str()));
                }

                drop(resp);
                current_target = validate_outbound_target_url(
                    next_url.as_str(),
                    req_spec.allow_private_origins,
                    req_spec.exclude_port,
                    StatusCode::BAD_GATEWAY,
                    "Disallowed redirect target",
                )
                .await
                .map_err(SafeUpstreamError::Ssrf)?;
                continue;
            }
        }

        return Ok(resp);
    }

    unreachable!("redirect loop exits via return or Err")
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
    uri: Uri,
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
    let is_proxy2 = uri.path() == "/proxy2";
    let allow_private = is_proxy2.then(|| get_trusted_local_network_origins(&state));
    let exclude_port = state.port.load(Ordering::Relaxed);
    let validated = match validate_outbound_target_url(
        parsed.as_str(),
        allow_private.as_ref(),
        exclude_port,
        StatusCode::BAD_REQUEST,
        "Disallowed target URL",
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return (err.status, Json(json!({ "error": err.message }))).into_response(),
    };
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
    let body_bytes = if method != Method::GET && method != Method::HEAD {
        axum::body::to_bytes(body, 2 * 1024 * 1024 * 1024).await.ok()
    } else {
        None
    };
    let reject_redirects = headers
        .get("risu-redirect")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("manual"));
    let resp = match send_safe_upstream_request(
        &state,
        SafeUpstreamRequest {
            target: validated,
            method,
            headers: header,
            body: body_bytes,
            timeout: std::time::Duration::from_millis(idle_ms.max(timeout_ms.unwrap_or(idle_ms))),
            max_redirects: PROXY_MAX_REDIRECTS,
            reject_redirects,
            allow_private_origins: allow_private.as_ref(),
            exclude_port,
        },
    )
    .await
    {
        Ok(resp) => resp,
        Err(SafeUpstreamError::Ssrf(err)) => {
            return (err.status, Json(json!({ "error": err.message }))).into_response();
        }
        Err(SafeUpstreamError::Request(err)) => {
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

pub const HUB_PROXY_MAX_REDIRECTS: usize = 1;

const HUB_EXTRA_REQ_STRIP_HEADERS: &[&str] = &[
    "origin",
    "referer",
    "x-risu-node-path",
    "x-session-id",
    "x-user-active",
];

const HUB_STRIP_RESPONSE_HEADERS: &[&str] = &[
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
    "set-cookie",
    "content-security-policy",
    "content-security-policy-report-only",
    "clear-site-data",
    "content-encoding",
    "content-length",
];

pub fn same_hub_origin(a: &url::Url, b: &url::Url) -> bool {
    if (a.scheme() != "https" && a.scheme() != "http") || a.scheme() != b.scheme() {
        return false;
    }
    if !a.username().is_empty()
        || a.password().is_some()
        || !b.username().is_empty()
        || b.password().is_some()
    {
        return false;
    }
    if a.origin() != b.origin() {
        return false;
    }
    let (Some(pa), Some(pb)) = (a.port_or_known_default(), b.port_or_known_default()) else {
        return false;
    };
    if pa != pb {
        return false;
    }
    let (Some(ca), Some(cb)) = (
        canonical_origin_from_url(a, false),
        canonical_origin_from_url(b, false),
    ) else {
        return false;
    };
    if ca != cb {
        return false;
    }
    match (a.host_str(), b.host_str()) {
        (Some(ha), Some(hb)) => normalize_target_host(ha) == normalize_target_host(hb),
        _ => false,
    }
}

pub fn build_validated_hub_url(original_uri: &str, base_hub_url: &str) -> Option<(url::Url, url::Url)> {
    let hub_base = url::Url::parse(base_hub_url).ok()?;
    if hub_base.scheme() != "https" && hub_base.scheme() != "http" {
        return None;
    }
    if !hub_base.username().is_empty() || hub_base.password().is_some() {
        return None;
    }
    let path_and_query = original_uri.strip_prefix("/hub-proxy")?;
    if !path_and_query.starts_with('/') {
        return None;
    }
    if path_and_query.contains('\r') || path_and_query.contains('\n') || path_and_query.contains('\0') {
        return None;
    }
    let raw_path = path_and_query.split('?').next().unwrap_or(path_and_query);
    if raw_path.contains("//") || raw_path.contains("/\\") || raw_path.contains('\\') {
        return None;
    }
    let lower_path = raw_path.to_ascii_lowercase();
    if lower_path.contains("%00")
        || lower_path.contains("%0d")
        || lower_path.contains("%0a")
        || lower_path.contains("%5c")
    {
        return None;
    }
    let external = hub_base.join(path_and_query).ok()?;
    if !same_hub_origin(&external, &hub_base) {
        return None;
    }
    Some((hub_base, external))
}

fn relay_hub_response(resp: reqwest::Response, method: &Method) -> Response {
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut conn_tokens = HashSet::new();
    for val in resp.headers().get_all(axum::http::header::CONNECTION) {
        if let Ok(text) = val.to_str() {
            for token in text.split(',') {
                let clean = token.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    conn_tokens.insert(clean);
                }
            }
        }
    }
    let mut out_headers = HeaderMap::new();
    for (name, value) in resp.headers().iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if HUB_STRIP_RESPONSE_HEADERS.contains(&lower.as_str()) || conn_tokens.contains(&lower) {
            continue;
        }
        out_headers.append(name.clone(), value.clone());
    }
    out_headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    out_headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    let is_null_body =
        status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED || *method == Method::HEAD;
    let body = if is_null_body {
        Body::empty()
    } else {
        Body::from_stream(resp.bytes_stream())
    };
    let mut out = Response::new(body);
    *out.status_mut() = status;
    *out.headers_mut() = out_headers;
    out
}

#[allow(clippy::too_many_arguments)]
pub async fn hub_proxy_with<F, Fut, L>(
    state: Arc<AppState>,
    base_hub_url: &str,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
    allow_private_origins: Option<&HashSet<String>>,
    lookup: F,
    local_addrs_fn: L,
) -> Response
where
    F: Fn(String, u16) -> Fut,
    Fut: Future<Output = Result<Vec<IpAddr>, std::io::Error>>,
    L: Fn() -> HashSet<IpAddr>,
{
    let original_uri = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| uri.path());
    let Some((hub_base, external)) = build_validated_hub_url(original_uri, base_hub_url) else {
        return bad_request("Invalid hub path");
    };
    let exclude_port = state.port.load(Ordering::Relaxed);
    let mut current_target = match validate_outbound_target_url_with(
        external.as_str(),
        allow_private_origins,
        exclude_port,
        StatusCode::BAD_REQUEST,
        "Disallowed target URL",
        &lookup,
        &local_addrs_fn,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return (err.status, Json(json!({ "error": err.message }))).into_response(),
    };

    let needs_password = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        == Some("X-Node-Server-Auth");
    if needs_password {
        if let Err(fail) = check_auth(&state, &headers, false) {
            return auth_fail_response(fail);
        }
    }

    let mut req_map = Map::new();
    for (k, v) in headers.iter() {
        if let Ok(val) = v.to_str() {
            req_map.insert(k.as_str().to_string(), json!(val));
        }
    }
    let mut forwarded_headers: Vec<(String, String)> = normalize_forward_headers(&Value::Object(req_map))
        .into_iter()
        .filter(|(k, _)| !HUB_EXTRA_REQ_STRIP_HEADERS.contains(&k.to_ascii_lowercase().as_str()))
        .collect();
    forwarded_headers.push(("origin".to_string(), hub_base.origin().ascii_serialization()));
    if needs_password {
        forwarded_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
        let token = match sionyw_access_token(&state).await {
            Ok(token) => token,
            Err(err) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": err }))).into_response(),
        };
        forwarded_headers.push(("authorization".to_string(), format!("Bearer {token}")));
    }

    let mut current_method = method;
    let mut current_body = if current_method != Method::GET && current_method != Method::HEAD {
        axum::body::to_bytes(body, 2 * 1024 * 1024 * 1024).await.ok()
    } else {
        None
    };

    for hop in 0..=HUB_PROXY_MAX_REDIRECTS {
        let client = match build_pinned_client(&state, &current_target) {
            Ok(c) => c,
            Err(err) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("Proxy request failed: {err}") })),
                )
                    .into_response()
            }
        };
        let mut req = client
            .request(current_method.clone(), current_target.url.as_str())
            .timeout(std::time::Duration::from_secs(60));
        for (name, val) in &forwarded_headers {
            if let (Ok(hname), Ok(hval)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(val)) {
                req = req.header(hname, hval);
            }
        }
        if current_method != Method::GET && current_method != Method::HEAD {
            if let Some(bytes) = current_body.clone() {
                req = req.body(bytes);
            }
        }
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("Proxy request failed: {err}") })),
                )
                    .into_response()
            }
        };

        if resp.status().is_redirection() {
            if let Some(loc) = resp
                .headers()
                .get(axum::http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if hop >= HUB_PROXY_MAX_REDIRECTS {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": format!("Too many hub redirects (limit: {HUB_PROXY_MAX_REDIRECTS})") })),
                    )
                        .into_response();
                }
                let Ok(redirect_url) = current_target.url.join(loc) else {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": "Invalid hub redirect location" })),
                    )
                        .into_response();
                };
                if !same_hub_origin(&redirect_url, &hub_base) {
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(json!({ "error": "Hub redirected to a different origin" })),
                    )
                        .into_response();
                }
                let status_u16 = resp.status().as_u16();
                if (status_u16 == 303 && current_method != Method::GET && current_method != Method::HEAD)
                    || ((status_u16 == 301 || status_u16 == 302) && current_method == Method::POST)
                {
                    current_method = Method::GET;
                    current_body = None;
                    forwarded_headers
                        .retain(|(k, _)| !BODY_RELATED_HEADERS.contains(&k.to_ascii_lowercase().as_str()));
                }
                drop(resp);
                current_target = match validate_outbound_target_url_with(
                    redirect_url.as_str(),
                    allow_private_origins,
                    exclude_port,
                    StatusCode::BAD_GATEWAY,
                    "Disallowed hub redirect target",
                    &lookup,
                    &local_addrs_fn,
                )
                .await
                {
                    Ok(v) => v,
                    Err(err) => {
                        return (err.status, Json(json!({ "error": err.message }))).into_response()
                    }
                };
                continue;
            }
        }

        return relay_hub_response(resp, &current_method);
    }

    unreachable!("hub proxy redirect loop exits via return")
}

pub async fn hub_proxy(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    hub_proxy_with(
        state,
        HUB_URL,
        method,
        headers,
        uri,
        body,
        None,
        default_dns_lookup,
        collect_local_interface_ips,
    )
    .await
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

#[allow(clippy::too_many_arguments)]
async fn fanout_job(
    state: &AppState,
    job_id: &str,
    target: ValidatedOutboundTarget,
    headers: Value,
    method: Method,
    body_base64: String,
    timeout_ms: u64,
    allow_private_origins: HashSet<String>,
    exclude_port: u16,
) {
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
    let body_bytes = if !body_base64.is_empty() {
        base64::engine::general_purpose::STANDARD.decode(&body_base64).ok().map(bytes::Bytes::from)
    } else {
        None
    };
    let resp = send_safe_upstream_request(
        state,
        SafeUpstreamRequest {
            target,
            method,
            headers: header_pairs,
            body: body_bytes,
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
            emit(json!({ "type": "error", "status": err.status.as_u16(), "message": err.message })).await;
            finish_job(state, &job).await;
            return;
        }
        Err(SafeUpstreamError::Request(err)) => {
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
    let allow_private = get_trusted_local_network_origins(&state);
    let exclude_port = state.port.load(Ordering::Relaxed);
    let validated = match validate_outbound_target_url(
        &url,
        Some(&allow_private),
        exclude_port,
        StatusCode::BAD_REQUEST,
        "Disallowed target URL",
    )
    .await
    {
        Ok(v) => v,
        Err(err) => return (err.status, Json(json!({ "error": err.message }))).into_response(),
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
        let method_for_run = method.clone();
        let handle = tokio::spawn(async move {
            fanout_job(
                &state_for_run,
                &job_id_for_run,
                validated,
                fwd_headers,
                Method::from_bytes(method_for_run.as_bytes()).unwrap_or(Method::POST),
                body_base64,
                timeout_ms,
                allow_private,
                exclude_port,
            )
            .await;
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

pub async fn delete_proxy_stream_job(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Path(job_id): axum::extract::Path<String>,
) -> Response {
    if let Err(fail) = check_auth(&state, &headers, false) {
        return auth_fail_response(fail);
    }
    let job = state.proxy_jobs.jobs.lock().await.iter().find(|j| j.id == job_id).cloned();
    if let Some(job) = job {
        job.state.store(1, Ordering::Relaxed);
        if let Some(handle) = job.abort.lock().await.as_ref() {
            handle.abort();
        }
        job.notify.notify_waiters();
        job.done.notify_waiters();
        state.proxy_jobs.jobs.lock().await.retain(|j| j.id != job_id);
        state.proxy_jobs.clients.lock().await.remove(&job_id);
    }
    Json(json!({ "success": true })).into_response()
}

pub async fn proxy_stream_ws(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade, headers: HeaderMap, query: axum::extract::RawQuery, axum::extract::Path(job_id): axum::extract::Path<String>) -> Response {
    if !is_same_host_ws_request(&headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Forbidden origin" }))).into_response();
    }
    let auth = auth_header(&headers).unwrap_or_else(|| crate::httpx::query_param_of(&query, "risu-auth").unwrap_or_default());
    let mut auth_headers = headers.clone();
    if let Some(auth) = auth_header(&auth_headers).or_else(|| (!auth.is_empty()).then_some(auth)) {
        if let Ok(val) = HeaderValue::from_str(&auth) {
            auth_headers.insert("risu-auth", val);
        }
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
        assert!(!is_private_ipv4_host("169.254.1.1"));
        assert!(is_local_network_host("localhost"));
        assert!(is_local_network_host("litellm"));
        assert!(is_local_network_host("192.168.1.5"));
        assert!(is_local_network_host("fd00::1"));
        assert!(is_local_network_host("fc00::1"));
        assert!(!is_local_network_host("example.com"));
        assert!(!is_local_network_host("fe80::1"));
        assert!(!is_local_network_host("fd00:ec2::254"));
        assert!(!is_local_network_host("169.254.169.254"));
        assert!(!is_local_network_host("100.100.100.200"));
        assert!(!is_local_network_host("2852039166")); // decimal 169.254.169.254
        assert!(!is_local_network_host("134744072")); // decimal 8.8.8.8
        assert!(sanitize_target_url("http://192.168.1.2:1234/x").is_some());
        assert!(sanitize_target_url("https://example.com").is_none());
        assert!(sanitize_target_url("http://[fe80::1]:8080/x").is_none());
        assert!(sanitize_target_url("http://[fd00:ec2::254]/latest").is_none());
        assert!(is_blocked_proxy_metadata_host("169.254.169.254"));
        assert!(is_blocked_proxy_metadata_host("169.254.169.254."));
        assert!(is_blocked_proxy_metadata_host("metadata.google.internal."));
        assert!(is_blocked_proxy_metadata_host("metadata.google.internal.."));
        assert!(is_blocked_proxy_metadata_host("fd00:ec2::254"));
        assert!(is_blocked_proxy_metadata_host("[fd00:0ec2:0:0:0:0:0:0254]"));
        assert!(is_blocked_proxy_metadata_host("::ffff:169.254.169.254"));
        assert!(is_blocked_proxy_metadata_host("::ffff:a9fe:a9fe"));
        assert!(is_blocked_proxy_metadata_host("fe80::1%eth0"));
        assert!(is_blocked_proxy_metadata_host("0xa9fea9fe"));
        assert!(is_blocked_proxy_metadata_host("2852039166"));
        assert!(!is_blocked_proxy_metadata_host("fd-api.example.com"));
        assert!(is_allowed_server_register_host("a.risuai.xyz"));
        assert!(is_self_server_target_url(16177, &url::Url::parse("http://localhost:16177").unwrap()));
        assert!(is_self_server_target_url(16177, &url::Url::parse("http://localhost.:16177").unwrap()));
        assert!(is_self_server_target_url(16177, &url::Url::parse("http://[::ffff:127.0.0.1]:16177").unwrap()));
    }

    #[test]
    fn trailing_dots_and_parsed_ip_classification() {
        assert_eq!(normalize_target_host("Metadata.Google.Internal.."), "metadata.google.internal");
        assert_eq!(normalize_target_host("localhost."), "localhost");
        assert_eq!(normalize_target_host("[FD00:EC2::254]"), "fd00:ec2::254");
        assert_eq!(normalize_target_host("[fe80::1%eth0]"), "fe80::1");

        // Trailing-dot origins are never accepted into canonical origin allowlist.
        assert!(canonical_origin_from_url(&url::Url::parse("http://localhost.:8080/api").unwrap(), false).is_none());
        assert!(canonical_origin_from_url(&url::Url::parse("http://127.0.0.1.:8080/api").unwrap(), false).is_some()); // WHATWG canonicalizes single trailing dot on IPv4
        assert!(canonical_origin_from_url(&url::Url::parse("http://example.com.:443/").unwrap(), false).is_none());

        // Parsed IpAddr checks: loopback, RFC1918, link-local, metadata, ULA, unspecified, CGNAT, multicast/reserved, IPv4-mapped IPv6.
        for blocked in [
            "127.0.0.1", "127.255.255.254", "0.0.0.0", "0.1.2.3",
            "10.0.0.1", "172.16.0.1", "172.31.255.254", "192.168.1.1",
            "169.254.0.1", "169.254.169.254", "100.64.0.1", "100.127.255.254",
            "192.0.0.1", "198.18.0.1", "224.0.0.1", "240.0.0.1", "255.255.255.255",
            "::", "::1", "fc00::1", "fd12:3456:789a::1", "fe80::1", "febf::1", "fec0::1", "ff02::1", "100::1",
            "::ffff:127.0.0.1", "::ffff:7f00:1", "::ffff:10.0.0.1", "::ffff:169.254.169.254",
            "::ffff:0:127.0.0.1", "64:ff9b::127.0.0.1", "2002:7f00:0001::1",
            "0x7f000001", "2130706433", "0177.0.0.1", "127.1",
        ] {
            let ip = parse_ip_literal(blocked).unwrap_or_else(|| panic!("should parse as IP: {blocked}"));
            assert!(is_private_or_loopback_ip(ip), "should block non-global IP: {blocked} ({ip})");
        }

        // Public IPs are allowed, and hostnames starting with fc/fd are NOT misclassified as IPv6 ULA.
        for public in ["93.184.216.34", "1.1.1.1", "203.0.113.8", "2606:2800:220:1:248:1893:25c8:1946"] {
            let ip = parse_ip_literal(public).unwrap();
            assert!(!is_private_or_loopback_ip(ip), "public IP must not be blocked: {public}");
            assert!(!is_always_blocked_ip(ip), "public IP must not be always-blocked: {public}");
        }
        assert!(parse_ip_literal("fc-api.example.com").is_none());
        assert!(parse_ip_literal("fd.example.com").is_none());
    }

    #[test]
    fn configured_local_origins_respect_local_network_mode() {
        let off = json!({
            "localNetworkMode": false,
            "forceReplaceUrl": "http://127.0.0.1:11434/v1"
        });
        assert!(extract_configured_local_origins(&off, 6001).is_empty());

        let on = json!({
            "localNetworkMode": true,
            "forceReplaceUrl": "http://127.0.0.1:11434/v1",
            "ollamaURL": "http://127.0.0.1:6001/self-must-exclude",
            "customModels": [
                { "url": "http://169.254.169.254/latest/meta-data/" },
                { "url": "http://[fd00:ec2::254]/latest/meta-data/" },
                { "url": "http://metadata.google.internal./computeMetadata/v1/" },
                { "url": "http://192.168.1.50:8080/v1" }
            ],
            "modelPresets": [
                {
                    "profileSnapshot": {
                        "endpoint": { "url": "http://[::1]:9090/v1" },
                        "schema": [
                            { "key": "ep", "mapsTo": { "target": "custom", "path": "endpointUrl" } }
                        ]
                    },
                    "userValues": { "ep": "http://local-llm.local:8000/chat" }
                }
            ]
        });
        let origins = extract_configured_local_origins(&on, 6001);
        assert!(origins.contains("http://127.0.0.1:11434"));
        assert!(origins.contains("http://192.168.1.50:8080"));
        assert!(origins.contains("http://[::1]:9090"));
        assert!(origins.contains("http://local-llm.local:8000"));
        assert!(!origins.contains("http://127.0.0.1:6001"));
        assert!(!origins.iter().any(|o| o.contains("169.254.169.254") || o.contains("ec2") || o.contains("metadata")));
    }

    #[tokio::test]
    async fn dns_resolution_and_self_target_ssrf_guards() {
        let local_ifaces = || -> HashSet<IpAddr> {
            [
                "10.1.2.3".parse::<IpAddr>().unwrap(),
                "2001:db8::1234".parse::<IpAddr>().unwrap(),
            ]
            .into_iter()
            .collect()
        };

        // DNS resolving to any private/loopback/link-local/metadata/ULA/mapped IP is blocked.
        for addr_str in [
            "127.0.0.1", "10.0.0.5", "172.16.0.10", "192.168.1.25",
            "169.254.169.254", "100.100.100.200", "100.64.0.5", "0.0.0.0",
            "::1", "::", "fc00::1", "fe80::1", "fd00:ec2::254",
            "::ffff:127.0.0.1", "::ffff:169.254.169.254",
        ] {
            let ip: IpAddr = addr_str.parse().unwrap();
            let res = validate_outbound_target_url_with(
                "https://rebind.example/v1/chat",
                None,
                6001,
                StatusCode::BAD_REQUEST,
                "Disallowed target URL",
                move |_, _| async move { Ok(vec![ip]) },
                local_ifaces,
            )
            .await;
            assert!(res.is_err(), "DNS -> {addr_str} must be blocked");
        }

        // Mixed DNS response with one public IP and one private IP must be rejected.
        let mixed = validate_outbound_target_url_with(
            "https://rebind.example/v1/chat",
            None,
            6001,
            StatusCode::BAD_REQUEST,
            "Disallowed target URL",
            |_, _| async {
                Ok(vec![
                    "203.0.113.8".parse().unwrap(),
                    "127.0.0.1".parse().unwrap(),
                ])
            },
            local_ifaces,
        )
        .await;
        assert!(mixed.is_err());

        // Self-target on listening port (including IPv4-mapped IPv6 via DNS) is blocked even when allowPrivateOrigins permits it.
        let allowed_self: HashSet<String> = ["http://model.example:6001".to_string()].into_iter().collect();
        let self_dns = validate_outbound_target_url_with(
            "http://model.example:6001/",
            Some(&allowed_self),
            6001,
            StatusCode::BAD_REQUEST,
            "Disallowed target URL",
            |_, _| async {
                Ok(vec![
                    "203.0.113.8".parse().unwrap(),
                    "::ffff:10.1.2.3".parse().unwrap(),
                ])
            },
            local_ifaces,
        )
        .await;
        assert!(self_dns.is_err());

        // Even with allowPrivateOrigins, DNS resolving to cloud metadata or link-local is STILL blocked.
        let allowed_local: HashSet<String> = ["http://local-llm.example:11434".to_string()].into_iter().collect();
        for meta in ["169.254.169.254", "fd00:ec2::254", "fe80::1", "100.100.100.200"] {
            let ip: IpAddr = meta.parse().unwrap();
            let res = validate_outbound_target_url_with(
                "http://local-llm.example:11434/api/chat",
                Some(&allowed_local),
                6001,
                StatusCode::BAD_REQUEST,
                "Disallowed target URL",
                move |_, _| async move { Ok(vec![ip]) },
                local_ifaces,
            )
            .await;
            assert!(res.is_err(), "allowPrivate DNS -> {meta} must still be blocked");
        }

        // Allowed external target (including hostname starting with "fd") succeeds and pins resolved IP.
        let ok_ext = validate_outbound_target_url_with(
            "https://fd-api.example.com/v1/chat",
            None,
            6001,
            StatusCode::BAD_REQUEST,
            "Disallowed target URL",
            |_, _| async { Ok(vec!["93.184.216.34".parse().unwrap()]) },
            local_ifaces,
        )
        .await
        .expect("public external target must succeed");
        assert_eq!(ok_ext.addrs, vec![SocketAddr::new("93.184.216.34".parse().unwrap(), 443)]);

        // External target on listening port is allowed when resolved IP is external.
        let ok_port = validate_outbound_target_url_with(
            "http://model.example:6001/",
            None,
            6001,
            StatusCode::BAD_REQUEST,
            "Disallowed target URL",
            |_, _| async { Ok(vec!["203.0.113.8".parse().unwrap()]) },
            local_ifaces,
        )
        .await;
        assert!(ok_port.is_ok());

        // Allowed configured local provider on another port succeeds.
        let allowed_lan: HashSet<String> = ["http://10.1.2.3:6002".to_string()].into_iter().collect();
        let ok_lan = validate_outbound_target_url_with(
            "http://10.1.2.3:6002/v1",
            Some(&allowed_lan),
            6001,
            StatusCode::BAD_REQUEST,
            "Disallowed target URL",
            |_, _| async { unreachable!("literal IP must not perform DNS lookup") },
            local_ifaces,
        )
        .await;
        assert!(ok_lan.is_ok());
    }

    #[test]
    fn forward_headers_strip() {
        let input = json!({ "risu-auth": "x", "risu-redirect": "manual", "accept": "*/*", "Content-Type": "t", "Authorization": "Bearer secret", "X-Provider-Token": "tok" });
        let out = normalize_forward_headers(&input);
        assert_eq!(out.len(), 4);
        assert!(out.iter().any(|(k, v)| k == "accept" && v == "*/*"));
        assert!(!out.iter().any(|(k, _)| k.eq_ignore_ascii_case("risu-redirect")));

        let cross = normalize_forward_headers_opts(&input, true);
        assert_eq!(cross.len(), 2);
        assert!(cross.iter().any(|(k, _)| k.eq_ignore_ascii_case("accept")));
        assert!(cross.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")));
        assert!(!cross.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")));
        assert!(!cross.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-provider-token")));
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

    fn make_target(host: &str, addrs: Vec<SocketAddr>) -> ValidatedOutboundTarget {
        let port = addrs[0].port();
        ValidatedOutboundTarget {
            url: url::Url::parse(&format!("https://{host}:{port}/v1/chat")).unwrap(),
            host_for_resolve: host.to_string(),
            normalized_host: normalize_target_host(host),
            port,
            addrs,
            is_literal_ip: false,
        }
    }

    #[test]
    fn pinned_client_cache_keys_and_reuses_same_host_and_sorted_addrs() {
        let cache = Mutex::new(PinnedClientCache::new(PINNED_CLIENT_CACHE_MAX_ENTRIES, PINNED_CLIENT_CACHE_TTL));
        let mut builds = 0usize;
        let ip1: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let ip2: SocketAddr = "93.184.216.35:443".parse().unwrap();
        let ip3: SocketAddr = "93.184.216.36:443".parse().unwrap();

        let t1 = make_target("Api.Example.Com", vec![ip2, ip1]);
        let t2 = make_target("api.example.com", vec![ip1, ip2, ip1]);
        let no_proxy: [Option<String>; 8] = Default::default();

        let _ = get_or_build_pinned_client_in(
            &cache,
            PinnedClientKey::from_target_with_proxy_env(&t1, no_proxy.clone()),
            |k| {
                builds += 1;
                build_fresh_pinned_client(k)
            },
        )
        .unwrap();
        assert_eq!(builds, 1);

        // Same normalized host and reordered/duplicate addrs hits cache.
        let _ = get_or_build_pinned_client_in(
            &cache,
            PinnedClientKey::from_target_with_proxy_env(&t2, no_proxy.clone()),
            |k| {
                builds += 1;
                build_fresh_pinned_client(k)
            },
        )
        .unwrap();
        assert_eq!(builds, 1);

        // Changed IP for same host misses cache.
        let t_diff_ip = make_target("api.example.com", vec![ip1, ip3]);
        let _ = get_or_build_pinned_client_in(
            &cache,
            PinnedClientKey::from_target_with_proxy_env(&t_diff_ip, no_proxy.clone()),
            |k| {
                builds += 1;
                build_fresh_pinned_client(k)
            },
        )
        .unwrap();
        assert_eq!(builds, 2);

        // Changed port for same host misses cache.
        let t_diff_port = make_target("api.example.com", vec!["93.184.216.34:8443".parse().unwrap()]);
        let _ = get_or_build_pinned_client_in(
            &cache,
            PinnedClientKey::from_target_with_proxy_env(&t_diff_port, no_proxy.clone()),
            |k| {
                builds += 1;
                build_fresh_pinned_client(k)
            },
        )
        .unwrap();
        assert_eq!(builds, 3);

        // Changed host for same IP misses cache.
        let t_diff_host = make_target("other.example.com", vec![ip1, ip2]);
        let _ = get_or_build_pinned_client_in(
            &cache,
            PinnedClientKey::from_target_with_proxy_env(&t_diff_host, no_proxy.clone()),
            |k| {
                builds += 1;
                build_fresh_pinned_client(k)
            },
        )
        .unwrap();
        assert_eq!(builds, 4);

        // Changed proxy env misses cache.
        let mut with_proxy = no_proxy;
        with_proxy[2] = Some("http://proxy.internal:3128".to_string());
        let _ = get_or_build_pinned_client_in(
            &cache,
            PinnedClientKey::from_target_with_proxy_env(&t2, with_proxy),
            |k| {
                builds += 1;
                build_fresh_pinned_client(k)
            },
        )
        .unwrap();
        assert_eq!(builds, 5);
    }

    #[test]
    fn pinned_client_cache_enforces_absolute_ttl_and_max_entries() {
        let mut cache = PinnedClientCache::new(2, Duration::from_secs(30));
        let t0 = Instant::now();
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

        let key_a = PinnedClientKey::from_target(&make_target("a.example", vec!["93.184.216.34:443".parse().unwrap()]));
        let key_b = PinnedClientKey::from_target(&make_target("b.example", vec!["93.184.216.35:443".parse().unwrap()]));
        let key_c = PinnedClientKey::from_target(&make_target("c.example", vec!["93.184.216.36:443".parse().unwrap()]));

        cache.insert_at(key_a.clone(), client.clone(), t0);
        // Hit at t0 + 20s updates last_used_at, NOT created_at.
        assert!(cache.get_at(&key_a, t0 + Duration::from_secs(20)).is_some());
        // At t0 + 30s, absolute TTL is reached -> must expire and miss.
        assert!(cache.get_at(&key_a, t0 + Duration::from_secs(30)).is_none());

        // Bounded LRU eviction when full within TTL.
        cache.insert_at(key_a.clone(), client.clone(), t0);
        cache.insert_at(key_b.clone(), client.clone(), t0 + Duration::from_secs(1));
        // Touch A so B becomes least recently used.
        assert!(cache.get_at(&key_a, t0 + Duration::from_secs(2)).is_some());
        cache.insert_at(key_c.clone(), client, t0 + Duration::from_secs(3));

        assert_eq!(cache.entries.len(), 2);
        assert!(cache.get_at(&key_a, t0 + Duration::from_secs(4)).is_some());
        assert!(cache.get_at(&key_b, t0 + Duration::from_secs(4)).is_none());
        assert!(cache.get_at(&key_c, t0 + Duration::from_secs(4)).is_some());
    }

    #[test]
    fn hub_url_and_origin_validation() {
        let (_, ok) = build_validated_hub_url("/hub-proxy/api/list?page=1", HUB_URL).unwrap();
        assert_eq!(ok.as_str(), "https://sv.risuai.xyz/api/list?page=1");
        assert!(build_validated_hub_url("/hub-proxy/", HUB_URL).is_some());

        for bad in [
            "/hub-proxy",
            "/other/echo",
            "/hub-proxy//evil.example/secret",
            "/hub-proxy/a//b",
            "/hub-proxy/\\evil.example/secret",
            "/hub-proxy/a\\b",
            "/hub-proxy/%5cevil.example/secret",
            "/hub-proxy/echo%0d%0aInjected:1",
            "/hub-proxy/echo%00bad",
            "/hub-proxy/echo\r\nBad:1",
            "/hub-proxy/echo\0bad",
        ] {
            assert!(
                build_validated_hub_url(bad, HUB_URL).is_none(),
                "expected hub path rejection for {bad:?}"
            );
        }

        let hub = url::Url::parse(HUB_URL).unwrap();
        assert!(same_hub_origin(&hub, &url::Url::parse("https://SV.RISUAI.XYZ:443/v1").unwrap()));
        assert!(!same_hub_origin(&hub, &url::Url::parse("https://sv.risuai.xyz./v1").unwrap()));
        assert!(!same_hub_origin(&hub, &url::Url::parse("http://sv.risuai.xyz/v1").unwrap()));
        assert!(!same_hub_origin(&hub, &url::Url::parse("https://sv.risuai.xyz:8443/v1").unwrap()));
        assert!(!same_hub_origin(&hub, &url::Url::parse("https://user@sv.risuai.xyz/v1").unwrap()));
        assert!(!same_hub_origin(&hub, &url::Url::parse("https://evil.example/v1").unwrap()));
    }
}