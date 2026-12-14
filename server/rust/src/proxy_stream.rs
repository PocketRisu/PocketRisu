//! Proxy layer (server.cjs `/proxy`, `/proxy2`, `/hub-proxy/*`,
//! `/proxy-stream-jobs`): reverse proxy with risu-header forwarding, idle
//! bound, local-network allowlist, hub relay and WS fan-out stream jobs.

use crate::auth::{auth_header, check_auth, AuthFail};
use crate::httpx::MaybeConnectInfo;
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
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

pub const HUB_URL: &str = "https://sv.risuai.xyz";

/// Hub relay target; tests point this at a local mock hub.
pub fn hub_url() -> String {
    std::env::var("POCKETRISU_HUB_URL").unwrap_or_else(|_| HUB_URL.to_string())
}
pub const PROXY_IDLE_TIMEOUT_MS: u64 = 600_000;
pub const PROXY_STREAM_DEFAULT_TIMEOUT_MS: u64 = 600_000;
pub const PROXY_STREAM_MAX_TIMEOUT_MS: u64 = 3_600_000;
pub const PROXY_STREAM_DEFAULT_HEARTBEAT_SEC: u64 = 15;
pub const PROXY_STREAM_HEARTBEAT_MIN_SEC: u64 = 5;
pub const PROXY_STREAM_HEARTBEAT_MAX_SEC: u64 = 60;
pub const PROXY_STREAM_MAX_ACTIVE_JOBS: usize = 64;
pub const PROXY_STREAM_MAX_BODY_BASE64_BYTES: usize = 8 * 1024 * 1024;
pub const PROXY_STREAM_GC_INTERVAL_MS: u64 = 60_000;
pub const PROXY_STREAM_DONE_GRACE_MS: u64 = 30_000;
const PROXY_STREAM_MAX_PENDING_EVENTS: usize = 512;
const PROXY_STREAM_MAX_PENDING_BYTES: usize = 2 * 1024 * 1024;

fn env_u64(name: &str, default: u64, min: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= min)
        .unwrap_or(default)
}

pub fn proxy_stream_gc_interval_ms() -> u64 {
    env_u64("POCKETRISU_PROXY_STREAM_GC_MS", PROXY_STREAM_GC_INTERVAL_MS, 50)
}

pub fn proxy_stream_done_grace_ms() -> u64 {
    env_u64("POCKETRISU_PROXY_STREAM_DONE_GRACE_MS", PROXY_STREAM_DONE_GRACE_MS, 0)
}

const FORWARD_HEADER_STRIP_LIST: &[&str] = &[
    "risu-auth", "risu-timeout-ms", "risu-redirect", "risu-url", "risu-header", "risu-location",
    "cookie", "host", "connection", "content-length", "transfer-encoding", "keep-alive",
    "proxy-connection", "te", "trailer", "upgrade", "proxy-authenticate", "proxy-authorization",
];

/// server.cjs `PROXY_MAX_REDIRECTS`.
pub const PROXY_MAX_REDIRECTS: usize = 5;
/// server.cjs:1591 — `/proxy`/`/proxy2` bodies are capped at 100mb, `/hub-proxy` at 1mb.
pub const PROXY_MAX_BODY_BYTES: usize = 100 * 1024 * 1024;
pub const HUB_PROXY_MAX_BODY_BYTES: usize = 1024 * 1024;

/// utils.cjs `REDIRECT_STATUS_CODES`.
fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// utils.cjs `BODY_RELATED_HEADERS`: dropped when a redirect turns the request into a GET.
const BODY_RELATED_HEADERS: &[&str] =
    &["content-length", "content-type", "content-encoding", "content-language", "content-location"];

/// utils.cjs `CROSS_ORIGIN_FORWARD_HEADERS`: only these carry over to another origin.
const CROSS_ORIGIN_FORWARD_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "user-agent",
    "range",
    "content-type",
    "content-encoding",
    "content-language",
];

fn cross_origin_forward_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter(|(k, _)| CROSS_ORIGIN_FORWARD_HEADERS.contains(&k.to_lowercase().as_str()))
        .collect()
}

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

// ── Outbound SSRF policy (utils.cjs validateOutboundTargetUrl) ───────────────

/// utils.cjs `normalizeHostForSecurity`: lowercase, no brackets/zone-id/trailing dot.
fn normalize_host_for_security(hostname: &str) -> String {
    let h = hostname.trim().to_lowercase();
    let h = h.strip_prefix('[').unwrap_or(&h);
    let h = h.strip_suffix(']').unwrap_or(h);
    let h = h.split('%').next().unwrap_or(h);
    h.trim_end_matches('.').to_string()
}

/// utils.cjs `localAddressKey`: an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`)
/// collapses to its embedded IPv4 so self-address lookups match across families.
fn local_address_key(ip: IpAddr) -> IpAddr {
    if let IpAddr::V6(v6) = ip {
        let g = v6.segments();
        if g[..5].iter().all(|group| *group == 0) && g[5] == 0xffff {
            return IpAddr::V4(Ipv4Addr::new(
                (g[6] >> 8) as u8,
                (g[6] & 0xff) as u8,
                (g[7] >> 8) as u8,
                (g[7] & 0xff) as u8,
            ));
        }
    }
    ip
}

/// utils.cjs `extractEmbeddedIpv4FromIpv6`: the transition prefixes that carry an
/// IPv4 payload (IPv4-mapped/-translated/-compatible, NAT64, 6to4).
fn embedded_ipv4(v6: &Ipv6Addr) -> Option<[u8; 4]> {
    let g = v6.segments();
    let tail = [(g[6] >> 8) as u8, (g[6] & 0xff) as u8, (g[7] >> 8) as u8, (g[7] & 0xff) as u8];
    if g[..5].iter().all(|group| *group == 0) && g[5] == 0xffff {
        return Some(tail); // ::ffff:0:0/96
    }
    if g[..4].iter().all(|group| *group == 0) && g[4] == 0xffff && g[5] == 0 {
        return Some(tail); // ::ffff:0:0:0/96
    }
    if g[..6].iter().all(|group| *group == 0) && !(g[6] == 0 && (g[7] == 0 || g[7] == 1)) {
        return Some(tail); // ::/96, minus :: and ::1
    }
    if g[0] == 0x0064 && g[1] == 0xff9b && g[2..6].iter().all(|group| *group == 0) {
        return Some(tail); // 64:ff9b::/96
    }
    if g[0] == 0x0064 && g[1] == 0xff9b && g[2] == 0x0001 {
        return Some(tail); // 64:ff9b:1::/48
    }
    if g[0] == 0x2002 {
        return Some([(g[1] >> 8) as u8, (g[1] & 0xff) as u8, (g[2] >> 8) as u8, (g[2] & 0xff) as u8]); // 2002::/16
    }
    None
}

fn always_blocked_ipv4(o: [u8; 4]) -> bool {
    let [a, b, c, d] = o;
    // 169.254.0.0/16 (link-local + AWS/GCP/Azure/Oracle IMDS) and 100.100.100.200 (Alibaba IMDS).
    (a == 169 && b == 254) || (a == 100 && b == 100 && c == 100 && d == 200)
}

/// utils.cjs `isAlwaysBlockedMetadataOrLinkLocalIp`.
pub fn is_always_blocked_metadata_or_link_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => always_blocked_ipv4(v4.octets()),
        IpAddr::V6(v6) => {
            let g = v6.segments();
            if (g[0] & 0xffc0) == 0xfe80 {
                return true; // fe80::/10
            }
            if g[0] == 0xfd00 && g[1] == 0x0ec2 {
                return true; // fd00:ec2::/32
            }
            embedded_ipv4(&v6).is_some_and(always_blocked_ipv4)
        }
    }
}

/// utils.cjs `isAlwaysBlockedMetadataOrLinkLocalHost`.
pub fn is_always_blocked_metadata_or_link_local_host(hostname: &str) -> bool {
    let h = normalize_host_for_security(hostname);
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
    h.parse::<IpAddr>().is_ok_and(is_always_blocked_metadata_or_link_local_ip)
}

fn private_or_loopback_ipv4(o: [u8; 4]) -> bool {
    let [a, b, c] = [o[0], o[1], o[2]];
    a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 224
}

/// utils.cjs `isPrivateOrLoopbackIp`.
pub fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => private_or_loopback_ipv4(v4.octets()),
        IpAddr::V6(v6) => {
            let g = v6.segments();
            if g[..7].iter().all(|group| *group == 0) && (g[7] == 0 || g[7] == 1) {
                return true; // :: and ::1
            }
            let a = g[0];
            if (a & 0xfe00) == 0xfc00 || (a & 0xffc0) == 0xfe80 || (a & 0xffc0) == 0xfec0 || (a & 0xff00) == 0xff00 {
                return true; // ULA, link-local, site-local, multicast
            }
            embedded_ipv4(&v6).is_some_and(private_or_loopback_ipv4)
        }
    }
}

/// utils.cjs `isLoopbackIp`.
fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 127 || o == [0, 0, 0, 0]
        }
        IpAddr::V6(v6) => {
            if let Some(o) = embedded_ipv4(&v6) {
                return o[0] == 127 || o == [0, 0, 0, 0];
            }
            v6 == Ipv6Addr::UNSPECIFIED || v6 == Ipv6Addr::LOCALHOST
        }
    }
}

/// utils.cjs `isLocalHostname`: names that cannot be reached from outside.
fn is_local_hostname(hostname: &str) -> bool {
    let h = normalize_host_for_security(hostname);
    if h.is_empty() {
        return true;
    }
    h == "localhost" || h.ends_with(".localhost") || h == "local" || h.ends_with(".local") || !h.contains('.')
}

/// utils.cjs `canonicalOriginFromUrl`: `scheme://host:port` with the default port
/// filled in and IPv6 hosts bracketed; trailing-dot hosts have no canonical origin.
fn canonical_origin_from_url(parsed: &url::Url) -> Option<String> {
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let raw = parsed.host_str()?.to_lowercase();
    if raw.is_empty() || raw.ends_with('.') {
        return None;
    }
    let host = normalize_host_for_security(&raw);
    let port = parsed.port_or_known_default()?;
    let host_part = if host.contains(':') { format!("[{host}]") } else { host };
    Some(format!("{}://{}:{}", parsed.scheme(), host_part, port))
}

/// utils.cjs `os.networkInterfaces()`, for the self-target check.
fn local_interface_addresses() -> Vec<IpAddr> {
    if_addrs::get_if_addrs()
        .map(|addrs| addrs.iter().filter_map(|addr| addr.ip().to_string().parse().ok()).collect())
        .unwrap_or_default()
}

#[derive(Debug)]
pub struct SsrfError {
    pub status: StatusCode,
    pub message: String,
}

#[derive(Debug)]
pub struct ValidatedTarget {
    pub url: url::Url,
    pub addresses: Vec<IpAddr>,
}

/// Options of utils.cjs `validateOutboundTargetUrl`. `self_port` is the port this
/// server listens on (0 when unknown) — utils.cjs `excludeLoopbackPorts`.
pub struct SsrfPolicy<'a> {
    pub allow_private_origins: &'a HashSet<String>,
    pub self_port: u16,
    /// The first hop answers 400; a hop a redirect handed us answers 502 (server.cjs).
    pub redirect_hop: bool,
}

impl SsrfPolicy<'_> {
    fn status(&self) -> StatusCode {
        if self.redirect_hop { StatusCode::BAD_GATEWAY } else { StatusCode::BAD_REQUEST }
    }
    fn message(&self) -> &'static str {
        if self.redirect_hop { "Disallowed redirect target" } else { "Disallowed target URL" }
    }
    fn denied(&self) -> SsrfError {
        SsrfError { status: self.status(), message: self.message().to_string() }
    }
    fn invalid(&self) -> SsrfError {
        SsrfError { status: self.status(), message: "Invalid target URL".to_string() }
    }
}

/// utils.cjs `validateOutboundTargetUrl` with the resolver and the interface list
/// injected, so the self-target policy is testable without touching DNS.
pub fn validate_outbound_target_with(
    raw_url: &str,
    policy: &SsrfPolicy,
    resolved: &[IpAddr],
    interfaces: &[IpAddr],
) -> Result<ValidatedTarget, SsrfError> {
    let raw = raw_url.trim();
    if raw.is_empty() {
        return Err(policy.invalid());
    }
    let parsed = url::Url::parse(raw).map_err(|_| policy.invalid())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(policy.invalid());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(policy.invalid());
    }
    let host = parsed.host_str().map(normalize_host_for_security).unwrap_or_default();
    if host.is_empty() {
        return Err(policy.invalid());
    }
    // Cloud metadata hosts/IPs and link-local addresses stay blocked no matter what
    // Local Network Mode says.
    if is_always_blocked_metadata_or_link_local_host(&host) {
        return Err(policy.denied());
    }
    let port = parsed.port_or_known_default().ok_or_else(|| policy.invalid())?;
    let allow_private = canonical_origin_from_url(&parsed)
        .is_some_and(|origin| policy.allow_private_origins.contains(origin.as_str()));
    let interface_keys: HashSet<IpAddr> = interfaces.iter().map(|ip| local_address_key(*ip)).collect();
    // A request aimed at our own listening port on our own address would hang the
    // server, so it is refused even when the origin is allowlisted.
    let is_self_address = |address: IpAddr| {
        policy.self_port > 0
            && policy.self_port == port
            && (is_loopback_ip(address) || interface_keys.contains(&local_address_key(address)))
    };
    let is_denied_address = |address: IpAddr| {
        is_always_blocked_metadata_or_link_local_ip(address)
            || is_self_address(address)
            || (!allow_private && is_private_or_loopback_ip(address))
    };

    if let Ok(address) = host.parse::<IpAddr>() {
        if is_denied_address(address) {
            return Err(policy.denied());
        }
        return Ok(ValidatedTarget { url: parsed, addresses: vec![address] });
    }
    if !allow_private && is_local_hostname(&host) {
        return Err(policy.denied());
    }
    if resolved.is_empty() {
        return Err(policy.denied());
    }
    for address in resolved {
        if is_denied_address(*address) {
            return Err(policy.denied());
        }
    }
    Ok(ValidatedTarget { url: parsed, addresses: resolved.to_vec() })
}

/// utils.cjs `validateOutboundTargetUrl`: resolve the host, then apply the policy
/// to every answer.
pub async fn validate_outbound_target_url(raw_url: &str, policy: &SsrfPolicy<'_>) -> Result<ValidatedTarget, SsrfError> {
    let parsed = url::Url::parse(raw_url.trim()).map_err(|_| policy.invalid())?;
    let host = parsed.host_str().map(normalize_host_for_security).unwrap_or_default();
    let port = parsed.port_or_known_default().unwrap_or(80);
    let allow_private = canonical_origin_from_url(&parsed)
        .is_some_and(|origin| policy.allow_private_origins.contains(origin.as_str()));
    // Never hand a host the policy rejects anyway to the resolver: a metadata
    // hostname can hang it for seconds.
    let needs_dns = host.parse::<IpAddr>().is_err()
        && !is_always_blocked_metadata_or_link_local_host(&host)
        && (allow_private || !is_local_hostname(&host));
    let resolved: Vec<IpAddr> = if !needs_dns {
        Vec::new()
    } else {
        tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|_| SsrfError { status: StatusCode::BAD_GATEWAY, message: "Failed to resolve proxy target host".to_string() })?
            .map(|socket| socket.ip())
            .collect()
    };
    validate_outbound_target_with(raw_url, policy, &resolved, &local_interface_addresses())
}

/// utils.cjs `extractConfiguredLocalOrigins`: the local endpoints the user
/// configured in database.bin — the only private origins Local Network Mode
/// unlocks. Origins pointing at our own listening port are dropped, so the
/// allowlist can never smuggle in a request to ourselves.
pub fn extract_configured_local_origins(db: &Value, self_port: u16) -> HashSet<String> {
    let mut origins = HashSet::new();
    if db.get("localNetworkMode").and_then(Value::as_bool) != Some(true) {
        return origins;
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut push = |value: Option<&Value>| {
        if let Some(s) = value.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            candidates.push(s.to_string());
        }
    };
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
        push(db.get(key));
    }
    for (parent, key) in [
        ("hypaCustomSettings", "url"),
        ("openaiCompatImage", "url"),
        ("deeplXOptions", "url"),
        ("oaiTTSConfig", "baseURL"),
    ] {
        push(db.get(parent).and_then(|nested| nested.get(key)));
    }
    if let Some(models) = db.get("customModels").and_then(Value::as_array) {
        for model in models {
            push(model.get("url"));
        }
    }
    if let Some(presets) = db.get("modelPresets").and_then(Value::as_array) {
        for preset in presets {
            let snapshot = preset.get("profileSnapshot");
            push(snapshot.and_then(|ps| ps.get("endpoint")).and_then(|endpoint| endpoint.get("url")));
            let user_values = preset.get("userValues");
            push(user_values.and_then(|values| values.get("endpointUrl")));
            let schema = snapshot.and_then(|ps| ps.get("schema")).and_then(Value::as_array);
            if let (Some(schema), Some(values)) = (schema, user_values) {
                for field in schema {
                    let maps_to = field.get("mapsTo");
                    let custom = maps_to.and_then(|m| m.get("target")).and_then(Value::as_str) == Some("custom")
                        && maps_to.and_then(|m| m.get("path")).and_then(Value::as_str) == Some("endpointUrl");
                    if custom {
                        if let Some(key) = field.get("key").and_then(Value::as_str) {
                            push(values.get(key));
                        }
                    }
                }
            }
        }
    }
    if let Some(presets) = db.get("botPresets").and_then(Value::as_array) {
        for preset in presets {
            for key in ["forceReplaceUrl", "forceReplaceUrl2", "koboldURL", "textgenWebUIBlockingURL"] {
                push(preset.get(key));
            }
        }
    }

    for candidate in candidates {
        let Ok(parsed) = url::Url::parse(candidate.trim()) else { continue };
        let host = normalize_host_for_security(parsed.host_str().unwrap_or(""));
        if is_always_blocked_metadata_or_link_local_host(&host) {
            continue;
        }
        let Some(origin) = canonical_origin_from_url(&parsed) else { continue };
        let points_at_us = self_port > 0
            && parsed.port_or_known_default() == Some(self_port)
            && (host == "localhost" || host.ends_with(".localhost") || host.parse::<IpAddr>().is_ok_and(is_loopback_ip));
        if points_at_us {
            continue;
        }
        origins.insert(origin);
    }
    origins
}

/// The database.bin object: the live cache, or the stored blob when nothing has
/// loaded it yet. Never holds the cache mutex across an `.await`.
fn current_db_object(state: &AppState) -> Option<Value> {
    let cached = state.db_cache.lock().unwrap_or_else(|e| e.into_inner()).db.clone();
    if cached.is_some() {
        return cached;
    }
    let raw = state.db.kv_get(crate::db::DB_BLOB_KEY)?;
    crate::risu_save::decode_risu_save(&raw).ok()
}

/// server.cjs `getTrustedLocalNetworkOrigins`.
pub fn trusted_local_network_origins(state: &AppState) -> HashSet<String> {
    let self_port = state.port.load(std::sync::atomic::Ordering::Relaxed);
    current_db_object(state)
        .map(|db| extract_configured_local_origins(&db, self_port))
        .unwrap_or_default()
}

fn ssrf_response(err: SsrfError) -> Response {
    (err.status, Json(json!({ "error": err.message }))).into_response()
}

/// Body within the route's size bound. express's `limit` answers 413 instead of
/// quietly forwarding nothing.
async fn read_limited(headers: &HeaderMap, body: Body, limit: usize) -> Result<Vec<u8>, Response> {
    let declared = headers.get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    if declared.is_some_and(|len| len > limit as u64) {
        return Err(entity_too_large());
    }
    axum::body::to_bytes(body, limit)
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|_| entity_too_large())
}

fn entity_too_large() -> Response {
    (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "request entity too large" }))).into_response()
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
    let body = if matches!(
        status,
        StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
    ) {
        Body::empty()
    } else {
        Body::from_stream(resp.bytes_stream())
    };
    let mut out = Response::new(body);
    *out.status_mut() = status;
    *out.headers_mut() = out_headers;
    out
}

pub async fn reverse_proxy(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    query: axum::extract::RawQuery,
    remote: MaybeConnectInfo,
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
    let client_ip = remote.0.map(|a| a.ip().to_string()).unwrap_or_default();
    let risu_header_raw = headers.get("risu-header").and_then(|v| v.to_str().ok()).map(str::to_string);
    let req_headers: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
        .collect();
    let forward_headers = match build_reverse_proxy_headers(&req_headers, risu_header_raw.as_deref(), &client_ip) {
        Ok(header) => header,
        Err(resp) => return resp,
    };
    let body_bytes = if method == Method::GET || method == Method::HEAD {
        None
    } else {
        match read_limited(&headers, body, PROXY_MAX_BODY_BYTES).await {
            Ok(bytes) => Some(bytes),
            Err(resp) => return resp,
        }
    };
    // server.cjs: `/proxy` is default-deny; only `/proxy2` may reach the local
    // origins the user configured while Local Network Mode is on.
    let allow_private_origins = if uri.path() == "/proxy2" {
        trusted_local_network_origins(&state)
    } else {
        HashSet::new()
    };
    let reject_redirects = headers.get("risu-redirect").and_then(|v| v.to_str().ok()) == Some("manual");
    let timeout_ms = get_request_timeout_ms(headers.get("risu-timeout-ms").and_then(|v| v.to_str().ok()));
    let idle_ms = std::cmp::max(PROXY_IDLE_TIMEOUT_MS, timeout_ms.unwrap_or(0));
    let timeout = std::time::Duration::from_millis(idle_ms.max(timeout_ms.unwrap_or(idle_ms)));
    let self_port = state.port.load(std::sync::atomic::Ordering::Relaxed);
    // Redirects are followed one hop at a time, each hop re-validated (server.cjs
    // `requestSafeUpstreamStream`), because hop N may name a host hop 0 never did.
    let mut hop = 0usize;
    let mut current = parsed;
    let mut current_method = method.clone();
    let mut current_headers = forward_headers;
    let mut current_body = body_bytes;
    loop {
        let policy = SsrfPolicy {
            allow_private_origins: &allow_private_origins,
            self_port,
            redirect_hop: hop > 0,
        };
        // The resolver's answers are what the policy judges. shortcut: reqwest has
        // no per-request DNS pin (utils.cjs `singleHttpRequestToAddress` has), so a
        // name is resolved a second time when the request goes out, and a
        // rebinding server could still reroute that hop.
        let validated = match validate_outbound_target_url(current.as_str(), &policy).await {
            Ok(validated) => validated,
            Err(err) => return ssrf_response(err),
        };
        let mut req = state
            .proxy_http
            .request(current_method.clone(), validated.url.as_str())
            .timeout(timeout);
        for (k, v) in &current_headers {
            if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                req = req.header(name, val);
            }
        }
        if let Some(bytes) = &current_body {
            req = req.body(bytes.clone());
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
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let redirect = is_redirect_status(status) && location.is_some();
        if redirect && reject_redirects {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Upstream redirects are disabled for this request" }))).into_response();
        }
        let Some(location) = redirect.then(|| location.unwrap_or_default()) else {
            return relay_response(resp, STRIPPED_RESPONSE_HEADERS, &[("cache-control", "private, no-store")]);
        };
        if hop == PROXY_MAX_REDIRECTS {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("Too many redirects (limit: {PROXY_MAX_REDIRECTS})") })),
            )
                .into_response();
        }
        let next = match current.join(&location) {
            Ok(next) => next,
            Err(_) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Invalid redirect location" }))).into_response(),
        };
        if next.origin() != current.origin() {
            current_headers = cross_origin_forward_headers(current_headers);
        }
        if status == 303 || ((status == 301 || status == 302) && current_method == Method::POST) {
            current_method = Method::GET;
            current_body = None;
            current_headers.retain(|(k, _)| !BODY_RELATED_HEADERS.contains(&k.to_lowercase().as_str()));
        }
        current = next;
        hop += 1;
    }
}

// ── Hub proxy ────────────────────────────────────────────────────────────────

pub async fn hub_proxy(State(state): State<Arc<AppState>>, method: Method, headers: HeaderMap, uri: Uri, body: Body) -> Response {
    let hub = match url::Url::parse(&hub_url()) {
        Ok(hub) => hub,
        Err(_) => return bad_request("Invalid hub URL"),
    };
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
    let body_bytes = if method == Method::GET || method == Method::HEAD {
        None
    } else {
        match read_limited(&headers, body, HUB_PROXY_MAX_BODY_BYTES).await {
            Ok(bytes) => Some(bytes),
            Err(resp) => return resp,
        }
    };
    let token = if needs_password {
        match sionyw_access_token(&state).await {
            Ok(token) => token,
            Err(err) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": err }))).into_response(),
        }
    } else {
        String::new()
    };
    // The hub may hand us a redirect, but never somewhere else: leaving the hub
    // origin would turn it into an open proxy (server.cjs `hubProxyFunc`).
    let mut hop = 0usize;
    let mut current = external;
    let mut current_method = method.clone();
    let mut current_body = body_bytes;
    loop {
        let mut req = state
            .proxy_http
            .request(current_method.clone(), current.as_str())
            .timeout(std::time::Duration::from_secs(60));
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
            req = req.header("authorization", format!("Bearer {token}"));
        }
        if let Some(bytes) = &current_body {
            req = req.body(bytes.clone());
        }
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("Proxy request failed: {err}") }))).into_response(),
        };
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(location) = location.filter(|_| is_redirect_status(status)) else {
            return relay_response(
                resp,
                &[
                    "content-encoding", "content-length", "transfer-encoding", "set-cookie", "content-security-policy", "content-security-policy-report-only",
                ],
                &[("x-content-type-options", "nosniff"), ("content-security-policy", "default-src 'none'; sandbox")],
            );
        };
        if hop == PROXY_MAX_REDIRECTS {
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": format!("Too many redirects (limit: {PROXY_MAX_REDIRECTS})") })),
            )
                .into_response();
        }
        let next = match current.join(&location) {
            Ok(next) => next,
            Err(_) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Invalid redirect location" }))).into_response(),
        };
        if next.origin() != hub.origin() {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Hub redirected to a different origin" }))).into_response();
        }
        if status == 303 || ((status == 301 || status == 302) && current_method == Method::POST) {
            current_method = Method::GET;
            current_body = None;
        }
        current = next;
        hop += 1;
    }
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
            job.updated_at.store(now_ms(), Ordering::Relaxed);
            let text = serde_json::to_string(&event).unwrap();
            let clients = state.proxy_jobs.clients.lock().await;
            let senders: Vec<_> = clients
                .get(job_id)
                .map(|list| list.iter().filter(|s| !s.is_closed()).cloned().collect())
                .unwrap_or_default();
            if senders.is_empty() {
                drop(clients);
                let mut events = job.events.lock().await;
                let added_bytes = text.len() as u64;
                events.push(text);
                let mut total = job.bytes.fetch_add(added_bytes, Ordering::Relaxed) + added_bytes;
                while (events.len() > PROXY_STREAM_MAX_PENDING_EVENTS
                    || total > PROXY_STREAM_MAX_PENDING_BYTES as u64)
                    && !events.is_empty()
                {
                    let removed = events.remove(0);
                    let removed_len = removed.len() as u64;
                    total = total.saturating_sub(removed_len);
                    job.bytes.store(total, Ordering::Relaxed);
                }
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

async fn finish_job(_state: &AppState, job: &ProxyJob) {
    if job.state.swap(1, Ordering::Relaxed) != 0 {
        return;
    }
    let now = now_ms();
    job.updated_at.store(now, Ordering::Relaxed);
    job.cleanup_at
        .store(now.saturating_add(proxy_stream_done_grace_ms()), Ordering::Relaxed);
    job.done.notify_waiters();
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
    let allow_private_origins = trusted_local_network_origins(&state);
    let policy = SsrfPolicy {
        allow_private_origins: &allow_private_origins,
        self_port: state.port.load(Ordering::Relaxed),
        redirect_hop: false,
    };
    if let Err(err) = validate_outbound_target_url(&url, &policy).await {
        return ssrf_response(err);
    }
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
        let running = jobs.iter().filter(|j| j.state.load(Ordering::Relaxed) == 0).count();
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
        let created = now_ms();
        let job = Arc::new(ProxyJob {
            id: job_id,
            target: url,
            kind: method,
            created_at: created,
            updated_at: AtomicU64::new(created),
            cleanup_at: AtomicU64::new(0),
            timeout_ms,
            state: AtomicU8::new(0),
            bytes: AtomicU64::new(0),
            notify: Arc::new(tokio::sync::Notify::new()),
            abort: tokio::sync::Mutex::new(None),
            events: tokio::sync::Mutex::new(Vec::new()),
            done: Arc::new(tokio::sync::Notify::new()),
        });
        jobs.push(job.clone());
        drop(jobs);
        let handle = tokio::spawn(async move {
            fanout_job(&state_for_run, &job_id_for_run, url_for_run, fwd_headers, Method::from_bytes(method_for_run.as_bytes()).unwrap_or(Method::POST), body_base64, timeout_ms).await;
        });
        *job.abort.lock().await = Some(handle.abort_handle());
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
    let job = {
        let mut jobs = state.proxy_jobs.jobs.lock().await;
        let pos = jobs.iter().position(|j| j.id == job_id);
        pos.map(|idx| jobs.remove(idx))
    };
    if let Some(job) = job {
        job.state.store(1, Ordering::Relaxed);
        if let Some(handle) = job.abort.lock().await.as_ref() {
            handle.abort();
        }
        job.notify.notify_waiters();
        job.done.notify_waiters();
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
    if let Some(auth) = auth_header(&auth_headers).or_else(|| (auth.as_str() != "").then_some(auth)) {
        match HeaderValue::from_str(&auth) {
            Ok(val) => {
                auth_headers.insert("risu-auth", val);
            }
            Err(_) => return bad_request("Invalid Authorization Header"),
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
        let (mut sink, mut stream) = socket.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending = {
            let mut clients = state.proxy_jobs.clients.lock().await;
            clients.entry(job_id.clone()).or_default().push(tx);
            let taken = std::mem::take(&mut *job.events.lock().await);
            job.bytes.store(0, Ordering::Relaxed);
            taken
        };
        let accepted = serde_json::to_string(&json!({ "type": "job_accepted", "jobId": job_id })).unwrap();
        let heartbeat = std::time::Duration::from_secs(normalize_heartbeat_sec(None));
        let mut send_ok = sink.send(axum::extract::ws::Message::Text(accepted.into())).await.is_ok();
        if send_ok {
            for event in pending {
                if sink.send(axum::extract::ws::Message::Text(event.into())).await.is_err() {
                    send_ok = false;
                    break;
                }
            }
        }
        let mut peer_closed = false;
        let mut close_echo: Option<Option<axum::extract::ws::CloseFrame>> = None;
        if send_ok {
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
                    msg = stream.next() => match msg {
                        Some(Ok(axum::extract::ws::Message::Close(frame))) => {
                            close_echo = Some(frame);
                            break 'outer;
                        }
                        None | Some(Err(_)) => {
                            peer_closed = true;
                            break 'outer;
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(frame) = close_echo {
            let _ = sink.send(axum::extract::ws::Message::Close(frame)).await;
            let _ = sink.close().await;
        } else if !peer_closed {
            let _ = sink.send(axum::extract::ws::Message::Close(None)).await;
            let _ = sink.close().await;
            let _ = tokio::time::timeout(std::time::Duration::from_millis(250), async {
                while let Some(Ok(m)) = stream.next().await {
                    if matches!(m, axum::extract::ws::Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
        }
        drop(rx);
        let no_clients_left = {
            let mut clients = state.proxy_jobs.clients.lock().await;
            let empty = if let Some(list) = clients.get_mut(&job_id) {
                list.retain(|c| !c.is_closed());
                list.is_empty()
            } else {
                true
            };
            if empty {
                clients.remove(&job_id);
            }
            empty
        };
        if no_clients_left && job.state.load(Ordering::Relaxed) != 0 {
            state.proxy_jobs.jobs.lock().await.retain(|j| j.id != job_id);
        }
    })
}

pub async fn gc_proxy_stream_jobs(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(proxy_stream_gc_interval_ms()));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tick.tick().await;
        let now = now_ms();
        let mut removed_ids = Vec::new();
        {
            let mut jobs = state.proxy_jobs.jobs.lock().await;
            let mut keep = Vec::with_capacity(jobs.len());
            for job in jobs.drain(..) {
                let is_done = job.state.load(Ordering::Relaxed) != 0;
                if is_done {
                    let cleanup_at = job.cleanup_at.load(Ordering::Relaxed);
                    if cleanup_at > 0 && now >= cleanup_at {
                        removed_ids.push(job.id.clone());
                        continue;
                    }
                } else {
                    let updated = job.updated_at.load(Ordering::Relaxed);
                    let stale_limit = job.timeout_ms.saturating_mul(2).max(PROXY_STREAM_DEFAULT_TIMEOUT_MS);
                    if now.saturating_sub(updated) > stale_limit {
                        if let Some(handle) = job.abort.lock().await.as_ref() {
                            handle.abort();
                        }
                        removed_ids.push(job.id.clone());
                        continue;
                    }
                }
                keep.push(job);
            }
            *jobs = keep;
        }
        if !removed_ids.is_empty() {
            let mut clients = state.proxy_jobs.clients.lock().await;
            for id in &removed_ids {
                clients.remove(id);
            }
        }
        let live_ids: HashSet<String> = state
            .proxy_jobs
            .jobs
            .lock()
            .await
            .iter()
            .map(|j| j.id.clone())
            .collect();
        let mut clients = state.proxy_jobs.clients.lock().await;
        clients.retain(|id, list| {
            if !live_ids.contains(id) {
                return false;
            }
            list.retain(|c| !c.is_closed());
            !list.is_empty()
        });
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