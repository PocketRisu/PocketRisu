//! Proxy layer (server.cjs `/proxy`, `/proxy2`, `/hub-proxy/*`,
//! `/proxy-stream-jobs`): reverse proxy with risu-header forwarding, idle
//! bound, local-network allowlist, hub relay and WS fan-out stream jobs.

use crate::auth::{auth_header, check_auth, AuthFail};
use crate::httpx::MaybeConnectInfo;
use crate::state::{now_ms, AppState, ProxyJob, ProxyJobInner};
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
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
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
const PROXY_STREAM_WS_SEND_TIMEOUT_MS: u64 = 15_000;
const PROXY_STREAM_WS_CLOSE_TIMEOUT_MS: u64 = 500;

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
    crate::auth::is_same_host_browser_request(headers, None)
}

// ── Forward headers ──────────────────────────────────────────────────────────

fn is_valid_forward_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && HeaderName::from_bytes(name.as_bytes()).is_ok()
        && !value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        && HeaderValue::from_str(value).is_ok()
}

pub fn normalize_forward_headers(input: &Value) -> Vec<(String, String)> {
    let Some(map) = input.as_object() else { return Vec::new() };
    map.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s)))
        .filter(|(k, v)| is_valid_forward_header(k, v))
        .filter(|(k, _)| !FORWARD_HEADER_STRIP_LIST.contains(&k.to_lowercase().as_str()))
        .map(|(k, v)| (k.clone(), v.to_string()))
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
        let Some(obj) = parsed.as_object() else {
            return Err(bad_request("Invalid risu-header"));
        };
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                if !is_valid_forward_header(k, s) {
                    return Err(bad_request("Invalid risu-header"));
                }
            }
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

const MAX_PROXY_REQUEST_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;

pub fn get_request_timeout_ms(timeout_header: Option<&str>) -> Option<u64> {
    // server.cjs Number(): accept finite decimals, clamp huge values.
    let parsed: f64 = timeout_header?.trim().parse().ok()?;
    if parsed.is_finite() && parsed >= 1.0 {
        Some((parsed.floor().min(MAX_PROXY_REQUEST_TIMEOUT_MS as f64)) as u64)
    } else {
        None
    }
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
    hostname
        .to_lowercase()
        .trim_matches(|c| c == '[' || c == ']')
        .split('%')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_string()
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
pub fn normalize_host_for_security(hostname: &str) -> String {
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
    if g[0] == 0x2001 && g[1] == 0x0000 {
        // Teredo (2001:0000::/32): client IPv4 is bitwise-inverted in the last 32 bits.
        return Some([!(g[6] >> 8) as u8, !(g[6] & 0xff) as u8, !(g[7] >> 8) as u8, !(g[7] & 0xff) as u8]);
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
pub fn is_local_hostname(hostname: &str) -> bool {
    let h = normalize_host_for_security(hostname);
    if h.is_empty() {
        return true;
    }
    h == "localhost" || h.ends_with(".localhost") || h == "local" || h.ends_with(".local") || !h.contains('.')
}

/// utils.cjs `canonicalOriginFromUrl`: `scheme://host:port` with the default port
/// filled in and IPv6 hosts bracketed; trailing-dot hosts have no canonical origin.
pub fn canonical_origin_from_url(parsed: &url::Url) -> Option<String> {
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

#[derive(Debug, Clone)]
pub struct ValidatedTarget {
    pub url: url::Url,
    pub addresses: Vec<IpAddr>,
}

#[derive(Debug)]
struct PinnedDnsResolver {
    expected_host: String,
    addrs: Vec<SocketAddr>,
}

impl reqwest::dns::Resolve for PinnedDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let req_host = name.as_str().trim_end_matches('.');
        if req_host.eq_ignore_ascii_case(&self.expected_host) && !self.addrs.is_empty() {
            let addrs: Box<dyn Iterator<Item = SocketAddr> + Send> = Box::new(self.addrs.clone().into_iter());
            Box::pin(std::future::ready(Ok(addrs)))
        } else {
            let err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "DNS lookup refused for unpinned host",
            ));
            Box::pin(std::future::ready(Err(err)))
        }
    }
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
    read_timeout: Option<Duration>,
    disable_tcp_keepalive: bool,
}

impl PinnedClientKey {
    fn new(
        host_for_resolve: &str,
        normalized_host: &str,
        addrs: &[SocketAddr],
        read_timeout: Option<Duration>,
        disable_tcp_keepalive: bool,
    ) -> Self {
        let mut sorted_addrs = addrs.to_vec();
        sorted_addrs.sort();
        sorted_addrs.dedup();
        Self {
            runtime_id: tokio::runtime::Handle::try_current().ok().map(|h| h.id()),
            host_for_resolve: host_for_resolve.to_ascii_lowercase(),
            normalized_host: normalized_host.to_ascii_lowercase(),
            addrs: sorted_addrs,
            proxy_env: PROXY_ENV_KEYS.map(|k| std::env::var(k).ok()),
            read_timeout,
            disable_tcp_keepalive,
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
        Mutex::new(PinnedClientCache::new(
            PINNED_CLIENT_CACHE_MAX_ENTRIES,
            PINNED_CLIENT_CACHE_TTL,
        ))
    })
}

fn build_fresh_pinned_client(key: &PinnedClientKey) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = crate::state::configure_outbound_tls(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Some(PINNED_CLIENT_CACHE_TTL))
            .pool_max_idle_per_host(PINNED_CLIENT_POOL_MAX_IDLE_PER_HOST)
            .dns_resolver(Arc::new(PinnedDnsResolver {
                expected_host: key.normalized_host.clone(),
                addrs: key.addrs.clone(),
            })),
    );
    if let Some(rt) = key.read_timeout {
        builder = builder.read_timeout(rt);
    }
    if key.disable_tcp_keepalive {
        builder = builder.tcp_keepalive(None);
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
    let built = build_fn(&key)?;
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(guard.insert_at(key, built, Instant::now()))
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
    pub timeout: Duration,
    pub max_redirects: usize,
    pub reject_redirects: bool,
    pub allow_private_origins: Option<&'a HashSet<String>>,
    pub exclude_port: u16,
}

fn validated_outbound_from_target(t: ValidatedTarget) -> Result<ValidatedOutboundTarget, SsrfError> {
    let port = t.url.port_or_known_default().filter(|p| *p > 0).ok_or_else(|| SsrfError {
        status: StatusCode::BAD_REQUEST,
        message: "Invalid target URL".to_string(),
    })?;
    let host_for_resolve = t.url.host_str().unwrap_or("").to_string();
    let normalized_host = normalize_host_for_security(&host_for_resolve);
    let is_literal_ip = normalized_host.parse::<IpAddr>().is_ok();
    let addrs = t.addresses.iter().map(|ip| SocketAddr::new(*ip, port)).collect();
    Ok(ValidatedOutboundTarget {
        url: t.url,
        host_for_resolve,
        normalized_host,
        port,
        addrs,
        is_literal_ip,
    })
}

fn build_cached_pinned_client(
    state: &AppState,
    target: &ValidatedOutboundTarget,
) -> Result<reqwest::Client, reqwest::Error> {
    if target.is_literal_ip {
        return Ok(state.proxy_http.clone());
    }
    let key = PinnedClientKey::new(
        &target.host_for_resolve,
        &target.normalized_host,
        &target.addrs,
        None,
        false,
    );
    get_or_build_pinned_client_in(pinned_client_cache(), key, build_fresh_pinned_client)
}

/// Send an outbound HTTP/HTTPS request using pre-validated, DNS-pinned IPs with
/// optional bounded, per-hop SSRF-validated redirect handling.
pub async fn send_safe_upstream_request(
    state: &AppState,
    req_spec: SafeUpstreamRequest<'_>,
) -> Result<reqwest::Response, SafeUpstreamError> {
    let empty_origins = HashSet::new();
    let allow_private = req_spec.allow_private_origins.unwrap_or(&empty_origins);
    let mut current_target = req_spec.target;
    let mut current_method = req_spec.method;
    let mut current_headers = req_spec.headers;
    let mut current_body = req_spec.body;

    for hop in 0.. {
        let client = build_cached_pinned_client(state, &current_target)
            .map_err(SafeUpstreamError::Request)?;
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
        let is_redirect = is_redirect_status(status_u16);

        if req_spec.reject_redirects && is_redirect {
            return Err(SafeUpstreamError::Ssrf(SsrfError {
                status: StatusCode::BAD_GATEWAY,
                message: "Upstream redirects are disabled for this request".to_string(),
            }));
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
                    return Err(SafeUpstreamError::Ssrf(SsrfError {
                        status: StatusCode::BAD_GATEWAY,
                        message: format!("Too many redirects (limit: {})", req_spec.max_redirects),
                    }));
                }
                let next_url = current_target.url.join(location).map_err(|_| {
                    SafeUpstreamError::Ssrf(SsrfError {
                        status: StatusCode::BAD_GATEWAY,
                        message: "Invalid redirect location".to_string(),
                    })
                })?;

                if next_url.origin() != current_target.url.origin() {
                    current_headers = cross_origin_forward_headers(current_headers);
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
                let policy = SsrfPolicy {
                    allow_private_origins: allow_private,
                    self_port: req_spec.exclude_port,
                    redirect_hop: true,
                };
                let validated = validate_outbound_target_url(next_url.as_str(), &policy)
                    .await
                    .map_err(SafeUpstreamError::Ssrf)?;
                current_target = validated_outbound_from_target(validated)
                    .map_err(SafeUpstreamError::Ssrf)?;
                continue;
            }
        }

        return Ok(resp);
    }

    unreachable!("redirect loop exits via return or Err")
}

impl ValidatedTarget {
    /// Build or reuse a DNS-pinned client strictly pinned to `self.addresses` with redirects disabled.
    /// Fails closed on builder error rather than falling back to an unpinned client.
    pub fn build_pinned_client(
        &self,
        read_timeout: Option<std::time::Duration>,
        disable_tcp_keepalive: bool,
    ) -> Result<reqwest::Client, String> {
        let port = self
            .url
            .port_or_known_default()
            .filter(|p| *p > 0)
            .ok_or_else(|| "Invalid target URL".to_string())?;
        let raw_host = self.url.host_str().unwrap_or("");
        let expected_host = normalize_host_for_security(raw_host);
        if expected_host.is_empty() || self.addresses.is_empty() {
            return Err("Disallowed target URL".to_string());
        }
        let sock_addrs: Vec<SocketAddr> = self
            .addresses
            .iter()
            .map(|ip| SocketAddr::new(*ip, port))
            .collect();
        let key = PinnedClientKey::new(
            raw_host,
            &expected_host,
            &sock_addrs,
            read_timeout,
            disable_tcp_keepalive,
        );
        get_or_build_pinned_client_in(pinned_client_cache(), key, build_fresh_pinned_client)
            .map_err(|err| format!("Failed to build pinned client: {err}"))
    }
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
    let mut parsed = url::Url::parse(raw).map_err(|_| policy.invalid())?;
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

    // Strip any trailing dot on domain hosts AFTER the canonical_origin allowlist check
    // so outbound request URIs always match the pinned resolver key verbatim.
    if parsed.host_str().is_some_and(|h| h.ends_with('.')) && parsed.set_host(Some(&host)).is_err() {
        return Err(policy.invalid());
    }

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
    let port = parsed.port_or_known_default().ok_or_else(|| policy.invalid())?;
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
        match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
        {
            Ok(Ok(addrs)) => addrs.map(|socket| socket.ip()).collect(),
            Ok(Err(_)) => {
                return Err(SsrfError { status: StatusCode::BAD_GATEWAY, message: "Failed to resolve proxy target host".to_string() });
            }
            Err(_) => {
                return Err(SsrfError { status: StatusCode::GATEWAY_TIMEOUT, message: "Timed out resolving proxy target host".to_string() });
            }
        }
    };
    validate_outbound_target_with(raw, policy, &resolved, &local_interface_addresses())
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

fn try_cached_local_network_origins(state: &AppState) -> Option<Arc<HashSet<String>>> {
    let self_port = state.port.load(Ordering::Relaxed);
    let cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
    let db_ref = cache.db.as_ref()?;
    let gen = cache.gen;
    {
        let origins_cache = state.local_origins_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_gen, cached_port, ref set)) = *origins_cache {
            if cached_gen == gen && cached_port == self_port {
                return Some(Arc::clone(set));
            }
        }
    }
    let set = Arc::new(extract_configured_local_origins(db_ref, self_port));
    *state.local_origins_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((gen, self_port, Arc::clone(&set)));
    Some(set)
}

/// server.cjs `getTrustedLocalNetworkOrigins` (zero-clone read from cached DB
/// snapshot + memoized by `(db_cache.gen, self_port)` on AppState).
pub fn trusted_local_network_origins(state: &AppState) -> Arc<HashSet<String>> {
    if let Some(set) = try_cached_local_network_origins(state) {
        return set;
    }
    let self_port = state.port.load(Ordering::Relaxed);
    let Some(raw) = state.db.kv_get(crate::db::DB_BLOB_KEY) else {
        return Arc::new(HashSet::new());
    };
    let Ok(decoded) = crate::risu_save::decode_risu_save(&raw) else {
        return Arc::new(HashSet::new());
    };
    Arc::new(extract_configured_local_origins(&decoded, self_port))
}

pub async fn trusted_local_network_origins_async(state: &Arc<AppState>) -> Arc<HashSet<String>> {
    if let Some(set) = try_cached_local_network_origins(state) {
        return set;
    }
    let state_bg = Arc::clone(state);
    tokio::task::spawn_blocking(move || trusted_local_network_origins(&state_bg))
        .await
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
    "edge-control", "x-accel-expires",
];

fn is_hop_by_hop_header(lower: &str, connection_tokens: &HashSet<String>) -> bool {
    matches!(
        lower,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    ) || connection_tokens.contains(lower)
}

fn relay_response(
    resp: reqwest::Response,
    strip: &[&str],
    extra: &[(&'static str, &'static str)],
    deadline: Option<tokio::time::Instant>,
) -> Response {
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let is_bodyless = matches!(
        status,
        StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
    );
    let mut connection_tokens: HashSet<String> = HashSet::new();
    for val in resp.headers().get_all(axum::http::header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for tok in s.split(',') {
                let t = tok.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    connection_tokens.insert(t);
                }
            }
        }
    }
    let mut out_headers = HeaderMap::new();
    for (name, value) in resp.headers().iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if strip.contains(&lower.as_str())
            || is_hop_by_hop_header(&lower, &connection_tokens)
            || (is_bodyless && (lower == "content-length" || lower == "content-encoding"))
        {
            continue;
        }
        out_headers.append(name.clone(), value.clone());
    }
    for (name, value) in extra {
        out_headers.insert(HeaderName::from_static(name), HeaderValue::from_static(value));
    }
    let body = if is_bodyless {
        Body::empty()
    } else if let Some(dl) = deadline {
        let stream = futures_util::stream::unfold((resp.bytes_stream(), false), move |(mut s, done)| async move {
            if done {
                return None;
            }
            match tokio::time::timeout_at(dl, s.next()).await {
                Ok(Some(Ok(bytes))) => Some((Ok(bytes), (s, false))),
                Ok(Some(Err(err))) => Some((Err(std::io::Error::other(err)), (s, true))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Proxy response timed out",
                    )),
                    (s, true),
                )),
            }
        });
        Body::from_stream(stream)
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
    // server.cjs: `Authorization: X-SERVER-REGISTER*` is a client request for
    // the server's own auth code. It is never forwarded verbatim; only an HTTPS
    // risuai.xyz / sionyw.com target receives `Bearer <authcode>`.
    let mut forward_headers = forward_headers;
    let wants_server_register = method != Method::GET
        && method != Method::HEAD
        && headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("X-SERVER-REGISTER"));
    if wants_server_register {
        forward_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
        if parsed.scheme() == "https" && is_allowed_server_register_host(parsed.host_str().unwrap_or("")) {
            if let Ok(code) = tokio::fs::read_to_string(state.save_dir.join("__authcode")).await {
                let code = code.trim();
                if !code.is_empty() {
                    forward_headers.push(("authorization".into(), format!("Bearer {code}")));
                }
            }
        }
    }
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
    let allow_private_origins: Arc<HashSet<String>> = if uri.path() == "/proxy2" {
        trusted_local_network_origins_async(&state).await
    } else {
        Arc::new(HashSet::new())
    };
    let reject_redirects = headers.get("risu-redirect").and_then(|v| v.to_str().ok()) == Some("manual");
    let timeout_ms = get_request_timeout_ms(headers.get("risu-timeout-ms").and_then(|v| v.to_str().ok()));
    let idle_ms = timeout_ms.map(|ms| ms.min(PROXY_IDLE_TIMEOUT_MS)).unwrap_or(PROXY_IDLE_TIMEOUT_MS);
    let idle_timeout = std::time::Duration::from_millis(idle_ms);
    let deadline = timeout_ms.and_then(|ms| tokio::time::Instant::now().checked_add(std::time::Duration::from_millis(ms)));
    let self_port = state.port.load(std::sync::atomic::Ordering::Relaxed);
    // Redirects are followed one hop at a time, each hop re-validated and pinned
    // (server.cjs `requestSafeUpstreamStream`), because hop N may name a host
    // hop 0 never did.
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
        let validated = match validate_outbound_target_url(current.as_str(), &policy).await {
            Ok(validated) => validated,
            Err(err) => return ssrf_response(err),
        };
        let pinned_client = match validated.build_pinned_client(Some(idle_timeout), false) {
            Ok(client) => client,
            Err(err) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": err }))).into_response(),
        };
        let mut req = pinned_client.request(current_method.clone(), validated.url.as_str());
        for (k, v) in &current_headers {
            if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                req = req.header(name, val);
            }
        }
        if let Some(bytes) = &current_body {
            req = req.body(bytes.clone());
        }
        let send_res = match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, req.send()).await {
                Ok(inner) => inner,
                Err(_) => {
                    let ms = timeout_ms.unwrap_or(idle_ms);
                    return (StatusCode::GATEWAY_TIMEOUT, Json(json!({ "error": format!("Proxy request timed out after {ms}ms") }))).into_response();
                }
            },
            None => req.send().await,
        };
        let resp = match send_res {
            Ok(resp) => resp,
            Err(err) => {
                let is_timeout = err.is_timeout();
                let message = if let (true, Some(ms)) = (is_timeout, timeout_ms) {
                    format!("Proxy request timed out after {ms}ms")
                } else if is_timeout {
                    format!("Proxy upstream sent nothing for {idle_ms}ms")
                } else {
                    format!("Proxy request failed: {}", err.without_url())
                };
                let status = if is_timeout { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY };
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
            return relay_response(resp, STRIPPED_RESPONSE_HEADERS, &[("cache-control", "private, no-store")], deadline);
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
        if (status == 303 && current_method != Method::GET && current_method != Method::HEAD)
            || ((status == 301 || status == 302) && current_method == Method::POST)
        {
            current_method = Method::GET;
            current_body = None;
            current_headers.retain(|(k, _)| !BODY_RELATED_HEADERS.contains(&k.to_lowercase().as_str()));
        }
        current = next;
        hop += 1;
    }
}

// ── Hub proxy ────────────────────────────────────────────────────────────────

pub const HUB_PROXY_MAX_REDIRECTS: usize = 1;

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
    let (Some(ca), Some(cb)) = (canonical_origin_from_url(a), canonical_origin_from_url(b)) else {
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
    let prefix = "/hub-proxy";
    if original_uri.len() < prefix.len() || !original_uri[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let path_and_query = &original_uri[prefix.len()..];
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

async fn default_hub_dns_lookup(host: String, port: u16) -> Result<Vec<IpAddr>, std::io::Error> {
    let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
    Ok(addrs.map(|sa| sa.ip()).collect())
}

fn collect_local_interface_ips() -> HashSet<IpAddr> {
    local_interface_addresses().into_iter().collect()
}

async fn validate_hub_target_with<F, Fut, L>(
    raw_url: &str,
    allow_private_origins: Option<&HashSet<String>>,
    exclude_port: u16,
    redirect_hop: bool,
    lookup: &F,
    local_addrs_fn: &L,
) -> Result<ValidatedOutboundTarget, SsrfError>
where
    F: Fn(String, u16) -> Fut,
    Fut: Future<Output = Result<Vec<IpAddr>, std::io::Error>>,
    L: Fn() -> HashSet<IpAddr>,
{
    let empty_origins = HashSet::new();
    let policy = SsrfPolicy {
        allow_private_origins: allow_private_origins.unwrap_or(&empty_origins),
        self_port: exclude_port,
        redirect_hop,
    };
    let parsed = url::Url::parse(raw_url.trim()).map_err(|_| policy.invalid())?;
    let host = parsed.host_str().map(normalize_host_for_security).unwrap_or_default();
    if host.is_empty() {
        return Err(policy.invalid());
    }
    let port = parsed.port_or_known_default().ok_or_else(|| policy.invalid())?;
    let allow_private = canonical_origin_from_url(&parsed)
        .is_some_and(|origin| policy.allow_private_origins.contains(origin.as_str()));
    let needs_dns = host.parse::<IpAddr>().is_err()
        && !is_always_blocked_metadata_or_link_local_host(&host)
        && (allow_private || !is_local_hostname(&host));
    let resolved = if needs_dns {
        lookup(host.clone(), port).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let interfaces: Vec<IpAddr> = local_addrs_fn().into_iter().collect();
    let validated = validate_outbound_target_with(raw_url, &policy, &resolved, &interfaces)?;
    validated_outbound_from_target(validated)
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
    let needs_password = headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("X-Node-Server-Auth");
    if needs_password {
        if let Err(fail) = check_auth(&state, &headers, false) {
            return auth_fail_response(fail);
        }
    }
    let exclude_port = state.port.load(Ordering::Relaxed);
    let mut current_target = match validate_hub_target_with(
        external.as_str(),
        allow_private_origins,
        exclude_port,
        false,
        &lookup,
        &local_addrs_fn,
    )
    .await
    {
        Ok(target) => target,
        Err(err) => return ssrf_response(err),
    };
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

    let connection_tokens: HashSet<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut forwarded_headers: Vec<(String, String)> = Vec::new();
    for (k, v) in headers.iter() {
        let lower = k.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "upgrade"
                | "content-length"
                | "x-risu-node-path"
                | "risu-auth"
                | "cookie"
                | "origin"
                | "referer"
                | "x-session-id"
                | "x-user-active"
                | "content-encoding"
                | "transfer-encoding"
        ) || connection_tokens.contains(&lower)
            || (needs_password && lower == "authorization")
        {
            continue;
        }
        if let Ok(val) = v.to_str() {
            forwarded_headers.push((lower, val.to_string()));
        }
    }
    forwarded_headers.push(("origin".to_string(), hub_base.origin().ascii_serialization()));
    if needs_password {
        forwarded_headers.push(("authorization".to_string(), format!("Bearer {token}")));
    }

    let mut current_method = method;
    let mut current_body = body_bytes;

    for hop in 0..=HUB_PROXY_MAX_REDIRECTS {
        let client = match build_cached_pinned_client(&state, &current_target) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("[HubProxy] pinned client build failed: {err}");
                return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Hub proxy request failed" }))).into_response();
            }
        };
        let mut req = client
            .request(current_method.clone(), current_target.url.as_str())
            .timeout(Duration::from_secs(60));
        for (name, val) in &forwarded_headers {
            if let (Ok(hname), Ok(hval)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(val)) {
                req = req.header(hname, hval);
            }
        }
        if current_method != Method::GET && current_method != Method::HEAD {
            if let Some(bytes) = &current_body {
                req = req.body(bytes.clone());
            }
        }
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                eprintln!("[HubProxy] request failed: {}", err.without_url());
                return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Hub proxy request failed" }))).into_response();
            }
        };
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(loc) = location.filter(|_| is_redirect_status(status)) {
            if hop >= HUB_PROXY_MAX_REDIRECTS {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "error": format!("Too many hub redirects (limit: {HUB_PROXY_MAX_REDIRECTS})") })),
                )
                    .into_response();
            }
            let Ok(redirect_url) = current_target.url.join(&loc) else {
                return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Invalid hub redirect location" }))).into_response();
            };
            if !same_hub_origin(&redirect_url, &hub_base) {
                return (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Hub redirected to a different origin" }))).into_response();
            }
            if (status == 303 && current_method != Method::GET && current_method != Method::HEAD)
                || ((status == 301 || status == 302) && current_method == Method::POST)
            {
                current_method = Method::GET;
                current_body = None;
                forwarded_headers.retain(|(k, _)| !BODY_RELATED_HEADERS.contains(&k.as_str()));
            }
            drop(resp);
            current_target = match validate_hub_target_with(
                redirect_url.as_str(),
                allow_private_origins,
                exclude_port,
                true,
                &lookup,
                &local_addrs_fn,
            )
            .await
            {
                Ok(v) => v,
                Err(err) => return ssrf_response(err),
            };
            continue;
        }
        let mut out = relay_response(
            resp,
            HUB_STRIP_RESPONSE_HEADERS,
            &[
                ("x-content-type-options", "nosniff"),
                ("content-security-policy", "default-src 'none'; sandbox"),
            ],
            None,
        );
        if current_method == Method::HEAD {
            *out.body_mut() = Body::empty();
        }
        return out;
    }

    unreachable!("hub proxy redirect loop exits via return")
}

pub async fn hub_proxy(State(state): State<Arc<AppState>>, method: Method, headers: HeaderMap, uri: Uri, body: Body) -> Response {
    let custom_hub = std::env::var("POCKETRISU_HUB_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_url = custom_hub.as_deref().unwrap_or(HUB_URL);
    let override_origins = custom_hub
        .as_deref()
        .and_then(|u| url::Url::parse(u).ok())
        .and_then(|u| canonical_origin_from_url(&u))
        .map(|origin| {
            let mut set = HashSet::new();
            set.insert(origin);
            set
        });
    hub_proxy_with(
        state,
        base_url,
        method,
        headers,
        uri,
        body,
        override_origins.as_ref(),
        default_hub_dns_lookup,
        collect_local_interface_ips,
    )
    .await
}

/// getSionywAccessToken: oauth refresh-token flow, cached in memory.
pub async fn sionyw_access_token(state: &AppState) -> Result<String, String> {
    let mut cached = state.sionyw_token_cache.lock().await;
    let now = now_ms();
    if let Some((ref tok, exp)) = *cached {
        if exp > now.saturating_add(60_000) && !tok.is_empty() {
            return Ok(tok.clone());
        }
    }
    let path = state.save_dir.join("__sionyw_client_data.json");
    let raw = tokio::fs::read_to_string(&path).await.map_err(|_| "No Sionyw client data found")?;
    let data: Value = serde_json::from_str(&raw).map_err(|_| "No Sionyw client data found")?;
    let refresh = data.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let client_id = data.get("client_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let client_secret = data.get("client_secret").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let resp = state
        .client
        .post("https://account.sionyw.com/account/api/oauth/token")
        .timeout(std::time::Duration::from_secs(15))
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
    if token.is_empty() {
        return Err("Failed to refresh Sionyw access token".into());
    }
    let expires_in_ms = token_data
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(3600)
        .saturating_mul(1000);
    let new_refresh = token_data.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("");
    if !new_refresh.is_empty() && new_refresh != refresh {
        if let Some(obj) = data.as_object() {
            let mut merged = obj.clone();
            merged.insert("refresh_token".into(), json!(new_refresh));
            if let Ok(bytes) = serde_json::to_vec(&merged) {
                let save_dir = state.save_dir.clone();
                let dest = path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let tmp = save_dir.join(format!(".__sionyw_client_data.{}.tmp", uuid::Uuid::new_v4()));
                    if crate::state::write_private_file_new(&tmp, &bytes).is_ok()
                        && std::fs::rename(&tmp, &dest).is_err()
                    {
                        let _ = std::fs::remove_file(&tmp);
                    }
                })
                .await;
            }
        }
    }
    *cached = Some((token.clone(), now_ms().saturating_add(expires_in_ms)));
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

async fn emit_proxy_event(job: &ProxyJob, event: Value) {
    let Ok(text) = serde_json::to_string(&event) else {
        return;
    };
    job.updated_at.store(now_ms(), Ordering::Relaxed);
    let mut inner = job.inner.lock().await;
    if inner.clients.is_empty() {
        let added = text.len() as u64;
        inner.events.push(text);
        inner.bytes = inner.bytes.saturating_add(added);
        while (inner.events.len() > PROXY_STREAM_MAX_PENDING_EVENTS
            || inner.bytes > PROXY_STREAM_MAX_PENDING_BYTES as u64)
            && !inner.events.is_empty()
        {
            let removed = inner.events.remove(0);
            inner.bytes = inner.bytes.saturating_sub(removed.len() as u64);
        }
        job.bytes.store(inner.bytes, Ordering::Relaxed);
    } else {
        inner.clients.retain(|sender| sender.try_send(text.clone()).is_ok());
    }
}

#[allow(clippy::too_many_arguments)]
async fn fanout_job(
    state: &AppState,
    job: Arc<ProxyJob>,
    validated: ValidatedTarget,
    headers: Value,
    method: Method,
    body_bytes: Option<Vec<u8>>,
    timeout_ms: u64,
) {
    use base64::Engine;

    let timeout_dur = std::time::Duration::from_millis(timeout_ms);
    let client = match validated.build_pinned_client(Some(timeout_dur), false) {
        Ok(c) => c,
        Err(err) => {
            emit_proxy_event(&job, json!({ "type": "error", "status": 502, "message": err })).await;
            finish_job(state, &job).await;
            return;
        }
    };
    let header_pairs = normalize_forward_headers(&headers);
    let mut req = client.request(method, validated.url.as_str()).timeout(timeout_dur);
    for (k, v) in &header_pairs {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            req = req.header(name, val);
        }
    }
    if let Some(bytes) = body_bytes {
        req = req.body(bytes);
    }
    let resp = tokio::select! {
        res = req.send() => res,
        _ = job.abort.cancelled() => {
            emit_proxy_event(&job, json!({ "type": "error", "status": 499, "message": "Proxy stream job aborted" })).await;
            finish_job(state, &job).await;
            return;
        }
    };
    let resp = match resp {
        Ok(resp) => resp,
        Err(err) => {
            let status = if err.is_timeout() { 504 } else { 502 };
            let message = format!("{}", err.without_url());
            emit_proxy_event(&job, json!({ "type": "error", "status": status, "message": message })).await;
            finish_job(state, &job).await;
            return;
        }
    };
    if is_redirect_status(resp.status().as_u16()) {
        emit_proxy_event(&job, json!({ "type": "error", "status": 502, "message": "Upstream redirects are disabled for this request" })).await;
        finish_job(state, &job).await;
        return;
    }
    let mut filtered = Map::new();
    for (k, v) in resp.headers() {
        let lower = k.as_str().to_lowercase();
        if matches!(lower.as_str(), "content-security-policy" | "content-security-policy-report-only" | "clear-site-data") {
            continue;
        }
        filtered.insert(lower, json!(v.to_str().unwrap_or("")));
    }
    emit_proxy_event(&job, json!({ "type": "upstream_headers", "status": resp.status().as_u16(), "headers": Value::Object(filtered) })).await;
    let mut stream = resp.bytes_stream();
    let mut stream_err: Option<(u16, String)> = None;
    loop {
        tokio::select! {
            chunk = stream.next() => match chunk {
                Some(Ok(bytes)) if !bytes.is_empty() => {
                    emit_proxy_event(&job, json!({ "type": "chunk", "dataBase64": base64::engine::general_purpose::STANDARD.encode(&bytes) })).await;
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => {
                    let st = if err.is_timeout() { 504 } else { 502 };
                    stream_err = Some((st, format!("{}", err.without_url())));
                    break;
                }
                None => break,
            },
            _ = job.abort.cancelled() => {
                stream_err = Some((499, "Proxy stream job aborted".to_string()));
                break;
            }
        }
    }
    if let Some((status, message)) = stream_err {
        emit_proxy_event(&job, json!({ "type": "error", "status": status, "message": message })).await;
    } else {
        emit_proxy_event(&job, json!({ "type": "done" })).await;
    }
    finish_job(state, &job).await;
}

async fn finish_job(_state: &AppState, job: &ProxyJob) {
    let mut inner = job.inner.lock().await;
    if job.state.swap(1, Ordering::AcqRel) != 0 {
        return;
    }
    inner.clients.clear();
    drop(inner);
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
    use base64::Engine;

    if let Err(fail) = check_auth(&state, &headers, false) {
        return auth_fail_response(fail);
    }
    let raw_url = body.get("url").and_then(|u| u.as_str()).unwrap_or("");
    if let Ok(parsed) = url::Url::parse(raw_url.trim()) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid target URL" }))).into_response();
        }
    }
    let Some(url) = sanitize_target_url(raw_url) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid target URL. Only local/private network http(s) endpoints are allowed." }))).into_response();
    };
    let allow_private_origins = trusted_local_network_origins_async(&state).await;
    let policy = SsrfPolicy {
        allow_private_origins: &allow_private_origins,
        self_port: state.port.load(Ordering::Relaxed),
        redirect_hop: false,
    };
    let validated = match validate_outbound_target_url(&url, &policy).await {
        Ok(v) => v,
        Err(err) => return ssrf_response(err),
    };
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("POST").to_uppercase();
    if !["POST", "GET", "PUT", "DELETE", "PATCH"].contains(&method.as_str()) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid method" }))).into_response();
    }
    let body_bytes: Option<Vec<u8>> = match body.get("bodyBase64") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if s.len() > PROXY_STREAM_MAX_BODY_BASE64_BYTES {
                return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "Request body too large" }))).into_response();
            }
            if s.is_empty() {
                None
            } else {
                let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(s) else {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid bodyBase64" }))).into_response();
                };
                Some(bytes)
            }
        }
        Some(_) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid bodyBase64" }))).into_response();
        }
    };
    let (job, heartbeat_sec) = {
        let mut jobs = state.proxy_jobs.jobs.lock().await;
        if jobs.len() >= PROXY_STREAM_MAX_ACTIVE_JOBS {
            let now = now_ms();
            let mut keep = Vec::with_capacity(jobs.len());
            for j in jobs.drain(..) {
                let is_done = j.state.load(Ordering::Relaxed) != 0;
                let cleanup_at = j.cleanup_at.load(Ordering::Relaxed);
                let reap = is_done && cleanup_at > 0 && now >= cleanup_at && j.inner.lock().await.clients.is_empty();
                if !reap {
                    keep.push(j);
                }
            }
            *jobs = keep;
        }
        if jobs.len() >= PROXY_STREAM_MAX_ACTIVE_JOBS {
            return (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": "Too many active stream jobs. Retry shortly." }))).into_response();
        }
        let heartbeat_sec = normalize_heartbeat_sec(body.get("heartbeatSec").and_then(|h| h.as_f64()));
        let timeout_ms = normalize_proxy_stream_timeout_ms(body.get("timeoutMs").and_then(|h| h.as_f64()));
        let job_id = uuid::Uuid::new_v4().to_string();
        let created = now_ms();
        let job = Arc::new(ProxyJob {
            id: job_id,
            target: validated.url.to_string(),
            kind: method.clone(),
            created_at: created,
            updated_at: AtomicU64::new(created),
            cleanup_at: AtomicU64::new(0),
            timeout_ms,
            heartbeat_sec,
            state: AtomicU8::new(0),
            bytes: AtomicU64::new(0),
            notify: Arc::new(tokio::sync::Notify::new()),
            abort: tokio_util::sync::CancellationToken::new(),
            inner: tokio::sync::Mutex::new(ProxyJobInner {
                clients: Vec::new(),
                events: Vec::new(),
                bytes: 0,
            }),
            done: Arc::new(tokio::sync::Notify::new()),
        });
        jobs.push(job.clone());
        drop(jobs);
        let state_for_run = state.clone();
        let job_for_run = job.clone();
        let fwd_headers = body.get("headers").cloned().unwrap_or(json!({}));
        let method_parsed = Method::from_bytes(method.as_bytes()).unwrap_or(Method::POST);
        tokio::spawn(async move {
            fanout_job(&state_for_run, job_for_run, validated, fwd_headers, method_parsed, body_bytes, timeout_ms).await;
        });
        (job, heartbeat_sec)
    };
    Json(json!({ "jobId": job.id, "heartbeatSec": heartbeat_sec })).into_response()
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
        job.abort.cancel();
        job.notify.notify_waiters();
        job.done.notify_waiters();
        job.inner.lock().await.clients.clear();
    }
    Json(json!({ "success": true })).into_response()
}

async fn ws_send(
    sink: &mut futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
    msg: axum::extract::ws::Message,
) -> Result<(), ()> {
    match tokio::time::timeout(
        std::time::Duration::from_millis(PROXY_STREAM_WS_SEND_TIMEOUT_MS),
        sink.send(msg),
    )
    .await
    {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

async fn ws_close_with_timeout(
    sink: &mut futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
    frame: Option<axum::extract::ws::CloseFrame>,
) {
    let timeout = std::time::Duration::from_millis(PROXY_STREAM_WS_CLOSE_TIMEOUT_MS);
    let _ = tokio::time::timeout(timeout, sink.send(axum::extract::ws::Message::Close(frame))).await;
    let _ = tokio::time::timeout(timeout, sink.close()).await;
}

pub async fn proxy_stream_ws(State(state): State<Arc<AppState>>, ws: WebSocketUpgrade, headers: HeaderMap, query: axum::extract::RawQuery, axum::extract::Path(job_id): axum::extract::Path<String>) -> Response {
    if !is_same_host_ws_request(&headers) {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "Forbidden origin" }))).into_response();
    }
    let mut auth_headers = headers.clone();
    if auth_header(&auth_headers).is_none() {
        if let Some(qa) = crate::httpx::query_param_of(&query, "risu-auth").filter(|s| !s.is_empty()) {
            match HeaderValue::from_str(&qa) {
                Ok(val) => {
                    auth_headers.insert("risu-auth", val);
                }
                Err(_) => return bad_request("Invalid Authorization Header"),
            }
        }
    }
    if let Err(fail) = check_auth(&state, &auth_headers, false) {
        return auth_fail_response(fail);
    }
    let job = state.proxy_jobs.jobs.lock().await.iter().find(|j| j.id == job_id).cloned();
    let Some(job) = job else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "Job not found" }))).into_response();
    };
    ws.max_message_size(64 * 1024).on_upgrade(move |socket| async move {
        let (mut sink, mut stream) = socket.split();
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (pending, already_done) = {
            let mut inner = job.inner.lock().await;
            let taken = std::mem::take(&mut inner.events);
            inner.bytes = 0;
            job.bytes.store(0, Ordering::Relaxed);
            let already_done = job.state.load(Ordering::Acquire) != 0;
            if !already_done {
                inner.clients.push(tx);
            }
            (taken, already_done)
        };
        let accepted = serde_json::to_string(&json!({ "type": "job_accepted", "jobId": job_id })).unwrap();
        let heartbeat = std::time::Duration::from_secs(job.heartbeat_sec.clamp(PROXY_STREAM_HEARTBEAT_MIN_SEC, PROXY_STREAM_HEARTBEAT_MAX_SEC));
        let mut send_ok = ws_send(&mut sink, axum::extract::ws::Message::Text(accepted.into())).await.is_ok();
        if send_ok {
            for event in pending {
                if ws_send(&mut sink, axum::extract::ws::Message::Text(event.into())).await.is_err() {
                    send_ok = false;
                    break;
                }
            }
        }
        let mut peer_closed = false;
        let mut close_echo: Option<Option<axum::extract::ws::CloseFrame>> = None;
        if send_ok && !already_done {
            let mut tick = tokio::time::interval(heartbeat);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            let mut awaiting_pong = false;
            'outer: loop {
                tokio::select! {
                    event = rx.recv() => match event {
                        Some(event) => {
                            if !event.is_empty() && ws_send(&mut sink, axum::extract::ws::Message::Text(event.into())).await.is_err() {
                                break 'outer;
                            }
                        }
                        None => break 'outer,
                    },
                    _ = job.abort.cancelled() => break 'outer,
                    _ = tick.tick() => {
                        if awaiting_pong {
                            break 'outer;
                        }
                        let ping_json = serde_json::to_string(&json!({ "type": "ping", "ts": now_ms() })).unwrap();
                        if ws_send(&mut sink, axum::extract::ws::Message::Text(ping_json.into())).await.is_err() {
                            break 'outer;
                        }
                        if ws_send(&mut sink, axum::extract::ws::Message::Ping(bytes::Bytes::new())).await.is_err() {
                            break 'outer;
                        }
                        awaiting_pong = true;
                    }
                    msg = stream.next() => match msg {
                        Some(Ok(axum::extract::ws::Message::Pong(_)))
                        | Some(Ok(axum::extract::ws::Message::Ping(_))) => {
                            awaiting_pong = false;
                        }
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
            ws_close_with_timeout(&mut sink, frame).await;
        } else if !peer_closed {
            ws_close_with_timeout(&mut sink, None).await;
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
            let mut inner = job.inner.lock().await;
            inner.clients.retain(|c| !c.is_closed());
            inner.clients.is_empty()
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
        let mut jobs = state.proxy_jobs.jobs.lock().await;
        let mut keep = Vec::with_capacity(jobs.len());
        for job in jobs.drain(..) {
            let is_done = job.state.load(Ordering::Relaxed) != 0;
            if is_done {
                let cleanup_at = job.cleanup_at.load(Ordering::Relaxed);
                let mut inner = job.inner.lock().await;
                inner.clients.retain(|c| !c.is_closed());
                if inner.clients.is_empty() && cleanup_at > 0 && now >= cleanup_at {
                    continue;
                }
            } else {
                let updated = job.updated_at.load(Ordering::Relaxed);
                let stale_limit = job.timeout_ms.saturating_mul(2).max(PROXY_STREAM_DEFAULT_TIMEOUT_MS);
                let hard_limit = job.timeout_ms.saturating_add(30_000);
                if now.saturating_sub(updated) > stale_limit || now.saturating_sub(job.created_at) > hard_limit {
                    job.state.store(1, Ordering::Relaxed);
                    job.abort.cancel();
                    job.inner.lock().await.clients.clear();
                    job.done.notify_waiters();
                    continue;
                }
            }
            keep.push(job);
        }
        *jobs = keep;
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
        assert!(is_blocked_proxy_metadata_host("169.254.169.254."));
        assert!(is_blocked_proxy_metadata_host("metadata.google.internal."));
        let teredo_meta: IpAddr = "2001:0000:4136:e378:8000:63bf:5601:5601".parse().unwrap(); // ~5601 = 169.254
        assert!(is_always_blocked_metadata_or_link_local_ip(teredo_meta));
        let teredo_loopback: IpAddr = "2001:0000:4136:e378:8000:63bf:80ff:fffe".parse().unwrap(); // ~80ff:fffe = 127.0.0.1
        assert!(is_private_or_loopback_ip(teredo_loopback));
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
        h.insert("host", HeaderValue::from_static("example.com:443"));
        h.insert("origin", HeaderValue::from_static("https://example.com"));
        assert!(is_same_host_ws_request(&h));
        h.insert("host", HeaderValue::from_static("example.com:80"));
        h.insert("origin", HeaderValue::from_static("http://example.com"));
        assert!(is_same_host_ws_request(&h));
        h.insert("host", HeaderValue::from_static("[::1]:16177"));
        h.insert("origin", HeaderValue::from_static("http://[::1]:16177"));
        assert!(is_same_host_ws_request(&h));
        h.insert("origin", HeaderValue::from_static("ws://[::1]:16177"));
        assert!(!is_same_host_ws_request(&h));
        h.insert("origin", HeaderValue::from_static("ftp://[::1]:16177"));
        assert!(!is_same_host_ws_request(&h));
        h.insert("host", HeaderValue::from_static("127.0.0.1:16177"));
        h.insert("origin", HeaderValue::from_static("http://127.0.0.1:16177"));
        h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!is_same_host_ws_request(&h));
        h.insert("sec-fetch-site", HeaderValue::from_static("same-site"));
        assert!(!is_same_host_ws_request(&h));
        h.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(is_same_host_ws_request(&h));
    }

    #[test]
    fn request_timeout_clamps_to_24h() {
        assert_eq!(get_request_timeout_ms(None), None);
        assert_eq!(get_request_timeout_ms(Some("0")), None);
        assert_eq!(get_request_timeout_ms(Some("500")), Some(500));
        assert_eq!(
            get_request_timeout_ms(Some("9000000000000000")),
            Some(MAX_PROXY_REQUEST_TIMEOUT_MS)
        );
    }
}