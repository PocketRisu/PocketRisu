//! HTTP plumbing: body extraction with per-route limits, file-path headers,
//! hex keys, asset mime safety.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body_util::BodyExt;
use serde_json::Value;

pub const JSON_LIMIT: usize = 100 * 1024 * 1024;
pub const RAW_LIMIT: usize = 2 * 1024 * 1024 * 1024;
pub const TEXT_LIMIT: usize = 100 * 1024 * 1024;
pub const DB_HEX_KEY: &str = "64617461626173652f64617461626173652e62696e";

pub enum BodyKind {
    Raw(Bytes),
    Text(String),
    Json(Value),
}

impl BodyKind {
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            BodyKind::Raw(b) => Some(b),
            BodyKind::Text(s) => Some(s.as_bytes()),
            BodyKind::Json(_) => None,
        }
    }
    pub fn as_json(&self) -> Value {
        match self {
            BodyKind::Json(v) => v.clone(),
            BodyKind::Text(s) => Value::String(s.clone()),
            BodyKind::Raw(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        }
    }
    pub fn into_json(&self) -> Value {
        self.as_json()
    }
}

pub fn wants_raw(path: &str) -> bool {
    let exact = ["/api/write", "/proxy", "/proxy2"];
    let prefix = ["/api/chat-content/", "/hub-proxy/"];
    exact.contains(&path) || prefix.iter().any(|p| path.starts_with(p))
}

pub async fn read_body(req: Request, path: &str) -> Result<BodyKind, (StatusCode, Value)> {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let limit = if wants_raw(path) { RAW_LIMIT } else if content_type.starts_with("text/") { TEXT_LIMIT } else { JSON_LIMIT };
    let body = req.into_body();
    let mut collected = Vec::new();
    let mut body = body;
    loop {
        match body.frame().await {
            Some(Ok(frame)) => {
                let data = frame.data_ref();
                if let Some(data) = data {
                    collected.extend_from_slice(data);
                }
                if collected.len() > limit {
                    return Err((StatusCode::PAYLOAD_TOO_LARGE, serde_json::json!({ "error": "request entity too large" })));
                }
            }
            Some(Err(_)) => return Err((StatusCode::BAD_REQUEST, serde_json::json!({ "error": "bad request" }))),
            None => break,
        }
    }
    let kind = if wants_raw(path) || content_type.starts_with("application/octet-stream") {
        BodyKind::Raw(Bytes::from(collected))
    } else if content_type.starts_with("text/") {
        BodyKind::Text(String::from_utf8_lossy(&collected).into_owned())
    } else if collected.is_empty() {
        BodyKind::Json(Value::Null)
    } else {
        match serde_json::from_slice::<Value>(&collected) {
            Ok(value) => BodyKind::Json(value),
            Err(_) => BodyKind::Raw(Bytes::from(collected)),
        }
    };
    Ok(kind)
}

pub fn normalize_file_path_header(value: Option<&str>) -> Option<String> {
    value.map(|v| v.trim().to_lowercase())
}

pub fn is_hex(value: &str) -> bool {
    let upper = value.trim().to_uppercase();
    !upper.is_empty() && upper.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn hex_to_string(hex: &str) -> Option<String> {
    let hex = hex.trim();
    if !is_hex(hex) {
        return None;
    }
    let padded = if hex.len() % 2 == 1 { format!("0{hex}") } else { hex.to_string() };
    let bytes: Vec<u8> = (0..padded.len() / 2)
        .map(|i| u8::from_str_radix(&padded[i * 2..i * 2 + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

pub fn string_to_hex(value: &str) -> String {
    value.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn safe_asset_mime(mime: &str) -> String {
    let lower = mime.split(';').next().unwrap_or("").trim().to_lowercase();
    if lower.is_empty()
        || lower == "text/html"
        || lower == "application/xhtml+xml"
        || lower == "image/svg+xml"
        || lower == "text/xml"
        || lower == "application/xml"
        || lower.contains("javascript")
        || lower.contains("ecmascript")
    {
        "application/octet-stream".to_string()
    } else {
        lower
    }
}

pub fn json_response(value: &Value) -> Response {
    let body = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response()
}

pub fn json_response_with(status: StatusCode, value: &Value) -> Response {
    let body = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response()
}

pub fn text_response(status: StatusCode, text: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        text.to_string(),
    )
        .into_response()
}

pub fn bytes_response(status: StatusCode, content_type: &str, bytes: Vec<u8>) -> Response {
    let mut builder = Response::builder().status(status);
    if let Ok(value) = HeaderValue::from_str(content_type) {
        builder = builder.header(header::CONTENT_TYPE, value);
    }
    builder.body(Body::from(bytes)).unwrap_or_else(|_| text_response(status, ""))
}

pub fn error_response(status: StatusCode, error: &str) -> Response {
    json_response_with(status, &serde_json::json!({ "error": error }))
}

pub fn send_error_json(status: StatusCode, error: &str, extra: Option<serde_json::Map<String, Value>>) -> Response {
    let mut map = serde_json::Map::new();
    map.insert("error".into(), Value::String(error.to_string()));
    if let Some(extra) = extra {
        for (k, v) in extra {
            map.insert(k, v);
        }
    }
    json_response_with(status, &Value::Object(map))
}

pub fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(|s| s.to_string())
}

/// req.ip: forwarded-for first (express trusts the proxy chain here).
pub fn header_remote_addr(headers: &HeaderMap) -> String {
    for name in ["x-forwarded-for", "x-real-ip"] {
        if let Some(value) = header_str(headers, name) {
            let first = value.split(',').next().unwrap_or("").trim();
            if !first.is_empty() {
                return first.to_string();
            }
        }
    }
    String::new()
}

pub fn query_json(query: &axum::extract::RawQuery) -> Value {
    let map: serde_json::Map<String, Value> = query
        .0
        .as_deref()
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            Some((percent_decode(k), Value::String(percent_decode(v))))
        })
        .collect();
    Value::Object(map)
}

pub fn query_param_of(query: &axum::extract::RawQuery, name: &str) -> Option<String> {
    query.0.as_deref().unwrap_or("").split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

pub fn remote_addr(req: &Request) -> Option<std::net::SocketAddr> {
    req.extensions()
        .get::<tokio::net::TcpStream>()
        .and_then(|c| c.peer_addr().ok())
}

pub fn x_session_id(req: &Request) -> Option<String> {
    header_str(req.headers(), "x-session-id")
}

pub fn x_user_active(req: &Request) -> bool {
    header_str(req.headers(), "x-user-active").as_deref() == Some("1")
}

pub fn query_param(req: &Request, name: &str) -> Option<String> {
    let uri = req.uri();
    let query = uri.query()?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == name {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

pub fn query_numbers(req: &Request, name: &str) -> Option<f64> {
    query_param(req, name).and_then(|v| v.parse::<f64>().ok())
}

pub fn is_loopback_request(req: &Request) -> bool {
    let Some(addr) = remote_addr(req) else { return true };
    let ip = addr.ip();
    ip.is_loopback()
}

pub fn request_body_text(kind: &BodyKind) -> String {
    kind.as_json().to_string()
}

/// Peer-address extractor that tolerates a missing `ConnectInfo` extension
/// (e.g. tower `oneshot` tests, or the TLS path before tls.rs inserts it):
/// axum's `Option<ConnectInfo<_>>` needs `OptionalFromRequestParts`, which
/// `ConnectInfo` does not implement.
#[derive(Debug, Clone, Copy)]
pub struct MaybeConnectInfo(pub Option<std::net::SocketAddr>);

impl<S> axum::extract::FromRequestParts<S> for MaybeConnectInfo
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|info| info.0),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        assert_eq!(string_to_hex("database/database.bin"), DB_HEX_KEY);
        assert_eq!(hex_to_string(DB_HEX_KEY).unwrap(), "database/database.bin");
        assert!(is_hex("abcDEF01"));
        assert!(!is_hex("abcz"));
        assert_eq!(normalize_file_path_header(Some(" AbC ")).unwrap(), "abc");
    }

    #[test]
    fn safe_mimes() {
        assert_eq!(safe_asset_mime("text/html; charset=x"), "application/octet-stream");
        assert_eq!(safe_asset_mime("IMAGE/PNG"), "image/png");
    }

    #[test]
    fn raw_paths() {
        assert!(wants_raw("/api/write"));
        assert!(wants_raw("/api/chat-content/a/b"));
        assert!(!wants_raw("/api/read"));
    }
}