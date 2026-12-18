//! JWT HS256 auth, session cookies, rate limiting and the checkAuth flows
//! (server.cjs auth section).

use crate::state::{now_ms, AppState, RateLimiter, SESSION_LIFETIME_MS};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;
use std::sync::{Mutex, PoisonError};

type HmacSha256 = Hmac<Sha256>;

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
    let exp = now + SESSION_LIFETIME_MS / 1000;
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
    ct_eq_bytes(a.as_bytes(), b.as_bytes())
}

pub fn parse_session_cookie(req_headers: &HeaderMap) -> Option<String> {
    let cookies = req_headers.get_all("cookie");
    for value in cookies {
        let Ok(text) = value.to_str() else { continue };
        for cookie in text.split(';') {
            let cookie = cookie.trim();
            if let Some((name, value)) = cookie.split_once('=') {
                if name.trim() == "risu-session" || name.trim().ends_with("-risu-session") {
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
        .or_else(|| req_headers.get("authorization"))
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_string())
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
    let header = auth_header(headers).ok_or_else(|| fail(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "Missing Authorization Header" })))?;
    let secret = lock(&state.jwt_secret).clone();
    let segments: Vec<&str> = header.split('.').collect();
    if segments.len() != 3 {
        return Err(fail(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "Invalid Authorization Header" })));
    }
    let (payload, _signature) = jwt_verify(&header, &secret)
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "Invalid Authorization Signature" })))?;
    let expires_at = payload.get("exp").and_then(|e| e.as_u64()).unwrap_or(0).saturating_mul(1000);
    let now = now_ms();
    if expires_at < now && !allow_expired {
        return Err(fail(StatusCode::UNAUTHORIZED, serde_json::json!({ "error": "Authorization Header Expired" })));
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
    let mut auth = check_auth(state, headers, opts.allow_expired)?;
    if opts.allow_expired {
        if let Some(max_age) = opts.max_expired_age_ms {
            let expires_at = auth
                .payload
                .get("exp")
                .and_then(|e| e.as_u64())
                .unwrap_or(0)
                .saturating_mul(1000);
            if now_ms().saturating_sub(expires_at) > max_age {
                return Err(fail(
                    StatusCode::UNAUTHORIZED,
                    serde_json::json!({ "error": "Authorization Header Expired" }),
                ));
            }
        }
    }
    let sid = headers.get("x-session-id").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let user_active = headers.get("x-user-active").and_then(|v| v.to_str().ok()) == Some("1");
    let check = state.session_lock.check_write(&sid, user_active);
    if !check.ok {
        return Err(fail(StatusCode::LOCKED, json!({ "error": "Session deactivated" })));
    }
    if opts.changes_data {
        state.session_lock.write_started();
        auth.end =
            Some(WriteEndGuard { _cap: crate::session_lock::WriteCap::start(state.session_lock.clone(), opts.replaces_data) });
    }
    Ok(auth)
}

pub fn rate_limit(state: &AppState, route: &str, headers: &HeaderMap, limit: u32, window_ms: u64) -> Option<(u64, u32)> {
    let ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
        })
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
    addr.map(|a| a.ip().is_loopback()).unwrap_or(true)
}

pub fn is_same_host_browser_request(headers: &HeaderMap, host: Option<&str>) -> bool {
    if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("cross-site"))
    {
        return false;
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
        return true;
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
    let req_host = req_host_raw.trim();
    if req_host.is_empty()
        || req_host.ends_with(':')
        || req_host
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@'))
    {
        return false;
    }
    let Ok(parsed_origin) = url::Url::parse(origin) else {
        return false;
    };
    let scheme = parsed_origin.scheme();
    if scheme != "http" && scheme != "https" {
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
    let Ok(parsed_host) = url::Url::parse(&format!("{scheme}://{req_host}")) else {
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

pub fn set_session_cookie(headers: &mut HeaderMap, token: &str, expires_at: u64, secure: bool) {
    let max_age = expires_at.saturating_sub(now_ms()) / 1000;
    let secure_flag = if secure { "; Secure" } else { "" };
    let value = format!(
        "risu-session={token}; HttpOnly; SameSite=Strict{secure_flag}; Max-Age={max_age}; Path=/"
    );
    headers.append("set-cookie", HeaderValue::from_str(&value).unwrap());
}

pub fn clear_session_cookie(headers: &mut HeaderMap) {
    let value = "risu-session=; HttpOnly; SameSite=Strict; Max-Age=0; Path=/".to_string();
    headers.append("set-cookie", HeaderValue::from_str(&value).unwrap());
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
        headers.insert("cookie", HeaderValue::from_str("__Host-risu-session=abc; other=1").unwrap());
        assert_eq!(parse_session_cookie(&headers).unwrap(), "abc");
    }

    #[test]
    fn same_host_browser_request_normalizes_default_ports() {
        let make = |origin: Option<&str>, host: Option<&str>| -> HeaderMap {
            let mut h = HeaderMap::new();
            if let Some(o) = origin {
                h.insert("origin", HeaderValue::from_str(o).unwrap());
            }
            if let Some(host_val) = host {
                h.insert("host", HeaderValue::from_str(host_val).unwrap());
            }
            h
        };

        // Absent Origin is allowed (non-browser client).
        assert!(is_same_host_browser_request(&make(None, None), None));

        // Default HTTP/HTTPS port normalization and case-insensitivity.
        assert!(is_same_host_browser_request(&make(Some("https://example.com"), Some("example.com:443")), None));
        assert!(is_same_host_browser_request(&make(Some("https://example.com:443"), Some("example.com")), None));
        assert!(is_same_host_browser_request(&make(Some("http://example.com"), Some("example.com:80")), None));
        assert!(is_same_host_browser_request(&make(Some("http://example.com:80"), Some("example.com")), None));
        assert!(is_same_host_browser_request(&make(Some("https://EXAMPLE.COM"), Some("example.com:443")), None));
        assert!(is_same_host_browser_request(&make(Some("https://example.com"), None), Some("example.com:443")));

        // IPv6 default port normalization & canonicalization.
        assert!(is_same_host_browser_request(&make(Some("https://[::1]"), Some("[::1]:443")), None));
        assert!(is_same_host_browser_request(&make(Some("https://[0:0:0:0:0:0:0:1]"), Some("[::1]:443")), None));
        assert!(is_same_host_browser_request(&make(Some("http://[::1]:80"), Some("[::1]")), None));

        // Mismatched ports and hosts are rejected.
        assert!(!is_same_host_browser_request(&make(Some("https://example.com"), Some("example.com:8443")), None));
        assert!(!is_same_host_browser_request(&make(Some("https://example.com"), Some("example.com:80")), None));
        assert!(!is_same_host_browser_request(&make(Some("http://example.com"), Some("example.com:443")), None));
        assert!(!is_same_host_browser_request(&make(Some("https://[::1]"), Some("[::1]:8443")), None));
        assert!(!is_same_host_browser_request(&make(Some("https://evil.example"), Some("example.com:443")), None));
    }

    #[test]
    fn same_host_browser_request_rejects_malformed_and_cross_site() {
        let make = |origin: &str, host: &str| -> HeaderMap {
            let mut h = HeaderMap::new();
            h.insert("origin", HeaderValue::from_str(origin).unwrap());
            if !host.is_empty() {
                h.insert("host", HeaderValue::from_str(host).unwrap());
            }
            h
        };

        // Non-http(s) or opaque origins.
        for bad_origin in [
            "ftp://example.com",
            "file:///etc/passwd",
            "ws://example.com",
            "null",
            "https://user@example.com",
            "https://example.com/path",
            "https://example.com?q=1",
            "https://example.com#frag",
        ] {
            assert!(
                !is_same_host_browser_request(&make(bad_origin, "example.com"), None),
                "expected rejection for origin {bad_origin}"
            );
        }

        // Malformed Host values.
        for bad_host in [
            "",
            "user@example.com",
            "example.com/path",
            "example.com?q=1",
            "example.com#frag",
            "example.com:",
            "example.com\\evil",
        ] {
            assert!(
                !is_same_host_browser_request(&make("https://example.com", bad_host), None),
                "expected rejection for host {bad_host:?}"
            );
        }

        // Sec-Fetch-Site: cross-site rejected even with matching origin/host.
        let mut cross_site = make("https://example.com", "example.com:443");
        cross_site.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!is_same_host_browser_request(&cross_site, None));

        // Duplicate Origin or duplicate Host headers rejected.
        let mut dup_origin = make("https://example.com", "example.com");
        dup_origin.append("origin", HeaderValue::from_static("https://example.com"));
        assert!(!is_same_host_browser_request(&dup_origin, None));

        let mut dup_host = make("https://example.com", "example.com");
        dup_host.append("host", HeaderValue::from_static("example.com"));
        assert!(!is_same_host_browser_request(&dup_host, None));
    }

    #[test]
    fn check_active_session_enforces_max_expired_age() {
        let dir = std::env::temp_dir().join(format!("prust-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = std::sync::Arc::new(crate::db::open_db(&dir).unwrap());
        db.kv_set("config/server-backup-path", dir.join("backups").to_string_lossy().as_bytes()).unwrap();
        let state = AppState::new(db, dir.clone(), None);
        let secret = state.jwt_secret.lock().unwrap().clone();

        let sign_with_exp = |exp_sec: u64| -> String {
            let header = b64url(serde_json::json!({ "typ": "JWT", "alg": "HS256" }).to_string().as_bytes());
            let payload = b64url(serde_json::json!({ "exp": exp_sec, "token": "t1" }).to_string().as_bytes());
            let input = format!("{header}.{payload}");
            let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
            mac.update(input.as_bytes());
            format!("{input}.{}", b64url(&mac.finalize().into_bytes()))
        };

        let now_sec = now_ms() / 1000;
        let too_old = sign_with_exp(now_sec.saturating_sub(3600));
        let mut h_old = HeaderMap::new();
        h_old.insert("risu-auth", HeaderValue::from_str(&too_old).unwrap());
        h_old.insert("x-session-id", HeaderValue::from_static("sess-1"));
        h_old.insert("x-user-active", HeaderValue::from_static("1"));
        let opts = CheckActiveSessionOpts {
            allow_expired: true,
            max_expired_age_ms: Some(15 * 60 * 1000),
            changes_data: false,
            allow_during_import: true,
            replaces_data: false,
        };
        let err = check_active_session(&state, &h_old, opts.clone()).unwrap_err();
        assert_eq!(err.status, StatusCode::UNAUTHORIZED);

        let recent = sign_with_exp(now_sec.saturating_sub(60));
        let mut h_recent = HeaderMap::new();
        h_recent.insert("risu-auth", HeaderValue::from_str(&recent).unwrap());
        h_recent.insert("x-session-id", HeaderValue::from_static("sess-1"));
        assert!(check_active_session(&state, &h_recent, opts).is_ok());

        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }
}