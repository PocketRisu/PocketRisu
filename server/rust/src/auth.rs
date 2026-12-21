//! JWT HS256 auth, session cookies, rate limiting and the checkAuth flows
//! (server.cjs auth section).

use crate::state::{now_ms, AppState, RateLimiter};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, PoisonError};

type HmacSha256 = Hmac<Sha256>;

/// JWT access token lifetime (5 minutes, matching server.cjs `createServerJwt`).
pub const JWT_LIFETIME_SECS: u64 = 5 * 60;

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

pub fn create_server_jwt(secret: &str) -> String {
    let now = now_ms() / 1000;
    let exp = now + JWT_LIFETIME_SECS;
    let header = serde_json::json!({ "typ": "JWT", "alg": "HS256" }).to_string();
    let payload = serde_json::json!({ "exp": exp, "iat": now, "token": uuid::Uuid::new_v4().to_string() }).to_string();
    let mut signer = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    let header_b64 = b64url(header.as_bytes());
    let payload_b64 = b64url(payload.as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    signer.update(signing_input.as_bytes());
    let sig = signer.finalize().into_bytes();
    format!("{header_b64}.{payload_b64}.{}", b64url(&sig))
}

pub fn jwt_verify(token: &str, secret: &str) -> Option<(serde_json::Value, String)> {
    let segments: Vec<&str> = token.split('.').collect();
    if segments.len() != 3 {
        return None;
    }
    let header = segments[0].to_string();
    let payload = segments[1].to_string();
    let signature = segments[2].to_string();
    // Verify signature before parsing JSON (server.cjs).
    let mut verifier = HmacSha256::new_from_slice(secret.as_bytes()).ok()?;
    verifier.update(format!("{header}.{payload}").as_bytes());
    let expected = verifier.finalize().into_bytes();
    let given = b64url_decode(&signature)?;
    if !ct_eq_bytes(&given, &expected) {
        return None;
    }
    let payload_json: serde_json::Value = serde_json::from_slice(&b64url_decode(&payload)?).ok()?;
    let header_json: serde_json::Value = serde_json::from_slice(&b64url_decode(&header)?).ok()?;
    if header_json.get("alg").and_then(|a| a.as_str()) != Some("HS256") {
        return None;
    }
    Some((payload_json, signature))
}

pub fn b64url(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

pub fn b64url_decode(data: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(data)
        .ok()
        .or_else(|| base64::engine::general_purpose::STANDARD.decode(data).ok())
}

pub fn timing_safe_string_equal(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ct_eq_bytes(&ha, &hb)
}

pub fn parse_session_cookie(req_headers: &HeaderMap) -> Option<String> {
    let cookies = req_headers.get_all("cookie");
    for value in cookies {
        let Ok(text) = value.to_str() else { continue };
        for cookie in text.split(';') {
            let cookie = cookie.trim();
            if let Some((name, value)) = cookie.split_once('=') {
                if name.trim() == "risu-session" {
                    return Some(value.trim().to_string());
                }
            }
        }
    }
    None
}

pub fn auth_header(req_headers: &HeaderMap) -> Option<String> {
    req_headers
        .get("risu-auth")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[derive(Debug, Clone)]
pub struct CheckActiveSessionOpts {
    pub allow_expired: bool,
    pub max_expired_age_ms: Option<u64>,
    pub changes_data: bool,
    pub allow_during_import: bool,
    /// server.cjs checkActiveSession replacesData: the cap never releases it.
    pub replaces_data: bool,
}

#[derive(Debug)]
pub struct AuthResult {
    pub payload: serde_json::Value,
    pub token: String,
    /// Ends the session write on drop (server.cjs prefinish/endSessionWrite).
    pub end: Option<WriteEndGuard>,
}

pub struct WriteEndGuard {
    _cap: crate::session_lock::WriteCap,
}

impl std::fmt::Debug for WriteEndGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteEndGuard").finish()
    }
}

#[derive(Debug, Clone)]
pub struct AuthFail {
    pub status: StatusCode,
    pub body: serde_json::Value,
}

fn fail(status: StatusCode, body: serde_json::Value) -> AuthFail {
    AuthFail { status, body }
}

impl IntoResponse for AuthFail {
    fn into_response(self) -> axum::response::Response {
        (self.status, Json(self.body)).into_response()
    }
}

/// checkAuth(req, res, returnOnlyStatus) core: verifies the risu-auth header
/// and returns the payload plus session token.
pub fn check_auth(state: &AppState, headers: &HeaderMap, allow_expired: bool) -> Result<AuthResult, AuthFail> {
    check_auth_with(state, headers, allow_expired, None)
}

/// Body-limit middleware parity: checkAuth(req, null, true) — returnOnlyStatus
/// never writes a response, allowExpired stays false (server.cjs auth gate).
pub fn check_auth_quiet(state: &AppState, headers: &HeaderMap) -> bool {
    check_auth_with(state, headers, false, None).is_ok()
}

/// checkAuth with the maxExpiredAgeSec grace window (server.cjs 3631-3706):
/// when the token is past `exp`, allow it only if `allow_expired` and the
/// age past expiry is within `max_expired_age_ms`.
pub fn check_auth_with(
    state: &AppState,
    headers: &HeaderMap,
    allow_expired: bool,
    max_expired_age_ms: Option<u64>,
) -> Result<AuthResult, AuthFail> {
    let header = auth_header(headers)
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "No auth header" })))?;
    let secret = lock(&state.jwt_secret).clone();
    let segments: Vec<&str> = header.split('.').collect();
    if segments.len() != 3 || segments.iter().any(|s| s.is_empty()) {
        return Err(fail(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "Invalid Token" })));
    }
    let (payload, _signature) = jwt_verify(&header, &secret)
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "Invalid Signature" })))?;
    let Some(exp_secs) = payload
        .get("exp")
        .and_then(|e| e.as_u64().or_else(|| e.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64)))
    else {
        return Err(fail(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "Invalid Token" })));
    };
    let expires_at = exp_secs.saturating_mul(1000);
    let now = now_ms();
    if expires_at < now {
        if !allow_expired {
            return Err(fail(StatusCode::UNAUTHORIZED, serde_json::json!({ "error": "Token Expired" })));
        }
        if let Some(max_age) = max_expired_age_ms {
            if now.saturating_sub(expires_at) > max_age {
                return Err(fail(StatusCode::UNAUTHORIZED, serde_json::json!({ "error": "Token Expired" })));
            }
        }
    }
    let token = payload.get("token").and_then(|t| t.as_str()).unwrap_or("").to_string();
    Ok(AuthResult { payload, token, end: None })
}

pub fn session_age_ms(state: &AppState, headers: &HeaderMap, token: &str) -> u64 {
    let _ = state;
    let _ = token;
    let _ = headers;
    now_ms()
}

/// Session-lock enforcement + `WriteCap` acquisition without requiring `risu-auth` JWT
/// (for session-cookie-authenticated routes like `POST /api/inlays/compress`).
pub fn check_session_lock_only(
    state: &AppState,
    headers: &HeaderMap,
    changes_data: bool,
    allow_during_import: bool,
    replaces_data: bool,
) -> Result<Option<WriteEndGuard>, AuthFail> {
    if state.account_import.is_blocking() && !allow_during_import {
        return Err(fail(
            StatusCode::LOCKED,
            json!({ "error": "A RisuAI account import is in progress", "code": "ACCOUNT_IMPORT_ACTIVE" }),
        ));
    }
    let sid = headers.get("x-session-id").and_then(|v| v.to_str().ok()).unwrap_or("");
    let user_active = headers.get("x-user-active").and_then(|v| v.to_str().ok()) == Some("1");
    let check = state.session_lock.check_write(sid, user_active);
    if !check.ok {
        return Err(fail(StatusCode::LOCKED, json!({ "error": "Session deactivated" })));
    }
    if changes_data {
        state.session_lock.write_started();
        Ok(Some(WriteEndGuard {
            _cap: crate::session_lock::WriteCap::start_with_patch_lock(
                state.session_lock.clone(),
                Some(Arc::clone(&state.patch_lock)),
                replaces_data,
            ),
        }))
    } else {
        Ok(None)
    }
}

/// checkActiveSession: auth + live session with expired-grace handling.
pub fn check_active_session(
    state: &AppState,
    headers: &HeaderMap,
    opts: CheckActiveSessionOpts,
) -> Result<AuthResult, AuthFail> {
    let blocking = state.account_import.is_blocking();
    if blocking && !opts.allow_during_import {
        return Err(fail(StatusCode::LOCKED, json!({ "error": "A RisuAI account import is in progress", "code": "ACCOUNT_IMPORT_ACTIVE" })));
    }
    let mut auth = check_auth_with(state, headers, opts.allow_expired, opts.max_expired_age_ms)?;
    auth.end = check_session_lock_only(
        state,
        headers,
        opts.changes_data,
        opts.allow_during_import,
        opts.replaces_data,
    )?;
    Ok(auth)
}

fn canonical_peer_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(v6)),
        other => other,
    }
}

/// Rate-limit by connected peer address only (`validate: { xForwardedForHeader: false }`
/// in server.cjs — spoofed `X-Forwarded-For`/`X-Real-IP` headers are never trusted).
pub fn rate_limit(
    state: &AppState,
    route: &str,
    remote: Option<std::net::SocketAddr>,
    limit: u32,
    window_ms: u64,
) -> Option<(u64, u32)> {
    let ip = remote
        .map(|addr| canonical_peer_ip(addr.ip()).to_string())
        .unwrap_or_else(|| "local".to_string());
    let key = format!("{route}:{ip}");
    let (allowed, reset_at) = state.rate_limiters.hit(&key, limit, window_ms);
    if allowed {
        None
    } else {
        Some((reset_at, limit))
    }
}

pub fn is_loopback_remote(addr: Option<std::net::SocketAddr>) -> bool {
    addr.is_some_and(|a| match a.ip() {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    })
}

/// Normalize and compare an HTTP(S) `Origin` header against the request `Host`
/// authority, handling default ports (`:80`/`:443`), IPv6 brackets, and case
/// folding while rejecting non-HTTP(S) schemes and malformed `Origin`/`Host` headers.
pub(crate) fn origin_matches_host(origin: &str, host: &str) -> bool {
    let origin_trimmed = origin.trim();
    let host_trimmed = host.trim();
    if origin_trimmed.is_empty()
        || host_trimmed.is_empty()
        || host_trimmed.ends_with(':')
        || host_trimmed
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
    {
        return false;
    }
    let Ok(parsed_origin) = url::Url::parse(origin_trimmed) else { return false };
    let scheme = parsed_origin.scheme();
    if !matches!(scheme, "http" | "https") {
        return false;
    }
    if !parsed_origin.username().is_empty()
        || parsed_origin.password().is_some()
        || parsed_origin.path() != "/"
        || parsed_origin.query().is_some()
        || parsed_origin.fragment().is_some()
    {
        return false;
    }
    let Ok(parsed_host) = url::Url::parse(&format!("{scheme}://{host_trimmed}")) else {
        return false;
    };
    if !parsed_host.username().is_empty()
        || parsed_host.password().is_some()
        || parsed_host.path() != "/"
        || parsed_host.query().is_some()
        || parsed_host.fragment().is_some()
    {
        return false;
    }
    match (
        parsed_origin.host_str(),
        parsed_origin.port_or_known_default(),
        parsed_host.host_str(),
        parsed_host.port_or_known_default(),
    ) {
        (Some(oh), Some(op), Some(rh), Some(rp)) => oh.eq_ignore_ascii_case(rh) && op == rp,
        _ => false,
    }
}

/// server.cjs isSameHostBrowserRequest (167-186): an explicit cross-site
/// fetch is rejected outright; a present Origin must match the request Host
/// authority (with default ports and case normalized); duplicate Origin/Host
/// headers are rejected; requests with no Origin (curl, server-to-server) are
/// allowed through.
pub fn is_same_host_browser_request(headers: &HeaderMap, host: Option<&str>) -> bool {
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        // server.cjs parity: only same-origin/none/absent pass; cross-site AND
        // same-site (cross-port/subdomain) signals are rejected outright.
        let site = site.trim();
        if !site.is_empty()
            && !site.eq_ignore_ascii_case("same-origin")
            && !site.eq_ignore_ascii_case("none")
        {
            return false;
        }
    }
    let mut origin_values = headers.get_all("origin").iter();
    let Some(origin_header) = origin_values.next() else {
        return true;
    };
    if origin_values.next().is_some() {
        return false;
    }
    let Ok(origin) = origin_header.to_str().map(str::trim) else {
        return false;
    };
    if origin.is_empty() {
        return false;
    }
    let req_host_raw = match host {
        Some(h) => h,
        None => {
            let mut host_values = headers.get_all("host").iter();
            let Some(h) = host_values.next() else {
                return false;
            };
            if host_values.next().is_some() {
                return false;
            }
            let Ok(s) = h.to_str() else {
                return false;
            };
            s
        }
    };
    origin_matches_host(origin, req_host_raw)
}

pub fn set_session_cookie(headers: &mut HeaderMap, token: &str, expires_at: u64, secure: bool) {
    let max_age = expires_at.saturating_sub(now_ms()) / 1000;
    let secure_flag = if secure { "; Secure" } else { "" };
    let value = format!(
        "risu-session={token}; HttpOnly; SameSite=Strict{secure_flag}; Max-Age={max_age}; Path=/"
    );
    if let Ok(val) = HeaderValue::from_str(&value) {
        headers.append("set-cookie", val);
    }
}

pub fn clear_session_cookie(headers: &mut HeaderMap) {
    let value = "risu-session=; HttpOnly; SameSite=Strict; Max-Age=0; Path=/".to_string();
    if let Ok(val) = HeaderValue::from_str(&value) {
        headers.append("set-cookie", val);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn timing_safe_string_equal_str(a: &str, b: &str) -> bool {
    timing_safe_string_equal(a, b)
}

pub fn login_rate_state() -> RateLimiter {
    RateLimiter::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_roundtrip() {
        let token = create_server_jwt("secret");
        let (payload, _) = jwt_verify(&token, "secret").unwrap();
        assert!(payload["token"].as_str().unwrap().contains('-'));
        assert!(jwt_verify(&token, "other").is_none());
    }

    #[test]
    fn tampered_jwt_fails() {
        let token = create_server_jwt("secret");
        let mut parts: Vec<String> = token.split('.').map(|s| s.to_string()).collect();
        parts[1].push('A');
        let tampered = parts.join(".");
        assert!(jwt_verify(&tampered, "secret").is_none());
    }

    #[test]
    fn cookie_parse() {
        let mut headers = HeaderMap::new();
        headers.insert("cookie", HeaderValue::from_str("__Host-risu-session=spoof; other=1").unwrap());
        assert!(parse_session_cookie(&headers).is_none(), "prefixed cookie must not shadow risu-session");
        headers.insert("cookie", HeaderValue::from_str("other=1; risu-session=abc").unwrap());
        assert_eq!(parse_session_cookie(&headers).unwrap(), "abc");
    }

    #[test]
    fn jwt_lifetime_is_five_minutes() {
        let token = create_server_jwt("secret");
        let (payload, _) = jwt_verify(&token, "secret").unwrap();
        let iat = payload["iat"].as_u64().unwrap();
        let exp = payload["exp"].as_u64().unwrap();
        assert_eq!(exp - iat, 5 * 60);
    }

    #[test]
    fn same_host_origin_normalization_and_rejections() {
        let mut h = HeaderMap::new();
        h.insert("origin", HeaderValue::from_static("https://example.com"));
        assert!(is_same_host_browser_request(&h, Some("example.com:443")));
        assert!(is_same_host_browser_request(&h, Some("EXAMPLE.COM")));
        assert!(!is_same_host_browser_request(&h, Some("example.com:80")));

        h.insert("origin", HeaderValue::from_static("http://example.com"));
        assert!(is_same_host_browser_request(&h, Some("example.com:80")));
        assert!(!is_same_host_browser_request(&h, Some("example.com:8080")));

        h.insert("origin", HeaderValue::from_static("http://[::1]:16177"));
        assert!(is_same_host_browser_request(&h, Some("[::1]:16177")));
        assert!(!is_same_host_browser_request(&h, Some("[::1]:16178")));

        for bad in ["ftp://example.com", "ws://127.0.0.1:16177", "null", "", "   "] {
            h.insert("origin", HeaderValue::from_static(bad));
            assert!(!is_same_host_browser_request(&h, Some("example.com")), "should reject {bad}");
            assert!(!is_same_host_browser_request(&h, Some("127.0.0.1:16177")), "should reject {bad}");
        }

        h.insert("origin", HeaderValue::from_static("http://127.0.0.1:16177"));
        assert!(!is_same_host_browser_request(&h, Some("evil.com@127.0.0.1:16177")));
        assert!(!is_same_host_browser_request(&h, Some("127.0.0.1:16177/path")));

        h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!is_same_host_browser_request(&h, Some("127.0.0.1:16177")));
    }

    #[test]
    fn set_session_cookie_skips_invalid_header_value() {
        let mut h = HeaderMap::new();
        set_session_cookie(&mut h, "bad\r\ntoken", now_ms() + 60_000, false);
        assert!(h.get("set-cookie").is_none());
    }
}