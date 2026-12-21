//! Auth / session / body-limit / asset / flush parity regressions against the
//! real pocketrisu-server binary (temp save dirs only — never the 12.9GB save).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pocketrisu-parity-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Server {
    child: Child,
    addr: SocketAddr,
    save: TempDir,
    stderr: Arc<Mutex<String>>,
}

impl Server {
    fn start(label: &str, password: Option<&str>) -> Self {
        let save = TempDir::new(label);
        if let Some(password) = password {
            fs::write(save.path().join("__password"), password).expect("seed password");
        }
        let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
        let mut child = Command::new(bin)
            .args(["--port", "0", "--save", &save.path().display().to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pocketrisu-server");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_stream = child.stderr.take().expect("stderr");
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_sink = Arc::clone(&stderr);
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr_stream);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = stderr_sink.lock() {
                    guard.push_str(&line);
                }
                line.clear();
            }
        });
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let res = reader.read_line(&mut line).map(|n| (n, line));
            let _ = tx.send(res);
            // Keep draining stdout so `main.rs`'s subsequent `println!` calls
            // never panic with BrokenPipe while the server is still booting.
            let mut sink = String::new();
            while let Ok(n) = reader.read_line(&mut sink) {
                if n == 0 {
                    break;
                }
                sink.clear();
            }
        });
        let (read_bytes, line) = rx.recv_timeout(Duration::from_secs(30)).expect("server startup").expect("read startup line");
        assert!(read_bytes > 0, "server exited before reporting listen address");
        let addr_str = line
            .trim()
            .strip_prefix("listening on http://")
            .unwrap_or_else(|| panic!("unexpected startup line: {line:?}"));
        let addr: SocketAddr = addr_str.parse().expect("listen addr");
        Self { child, addr, save, stderr }
    }

    fn stderr_text(&self) -> String {
        self.stderr.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn setup_code(&self) -> String {
        for _ in 0..50 {
            let text = self.stderr_text();
            if let Some(code) = parse_setup_code(&text) {
                return code;
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("setup code never appeared on stderr: {:?}", self.stderr_text());
    }

    fn jwt_secret(&self) -> String {
        fs::read_to_string(self.save.path().join("__jwt_secret"))
            .expect("__jwt_secret")
            .trim()
            .to_string()
    }

    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Resp {
        request(self.addr, method, path, headers, body)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_setup_code(stderr: &str) -> Option<String> {
    let marker = "(valid for 15 minutes): ";
    let rest = stderr.split_once(marker)?.1;
    let code = rest.lines().next()?.trim().to_string();
    if code.len() == 64 && code.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(code)
    } else {
        None
    }
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("body is not JSON ({e}): {:?}", String::from_utf8_lossy(&self.body)))
    }
    fn assert_no_store(&self) {
        assert_eq!(self.header("cache-control"), Some("no-store"), "expected cache-control: no-store");
    }
}

fn parse_resp(raw: &[u8]) -> Resp {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response: {:?}", String::from_utf8_lossy(raw)));
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad status line: {head:?}"));
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Resp { status, headers, body: raw[split + 4..].to_vec() }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(15))).expect("read timeout");
    stream.set_write_timeout(Some(Duration::from_secs(15))).expect("write timeout");
    stream
}

fn request(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Resp {
    let mut stream = connect(addr);
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    } else if method == "POST" || method == "PUT" || method == "PATCH" {
        raw.push_str("Content-Length: 0\r\n");
    }
    raw.push_str("Connection: close\r\n\r\n");
    stream.write_all(raw.as_bytes()).expect("write request");
    if let Some(body) = body {
        stream.write_all(body).expect("write body");
    }
    stream.flush().expect("flush");
    let mut raw_resp = Vec::new();
    match stream.read_to_end(&mut raw_resp) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !raw_resp.is_empty() => {}
        Err(err) => panic!("read response: {err:?}"),
    }
    parse_resp(&raw_resp)
}

fn request_chunked(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8], chunk_size: usize) -> Resp {
    let mut stream = connect(addr);
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str("Connection: close\r\n\r\n");
    stream.write_all(raw.as_bytes()).expect("write headers");
    for part in body.chunks(chunk_size) {
        stream.write_all(format!("{:x}\r\n", part.len()).as_bytes()).expect("chunk header");
        stream.write_all(part).expect("chunk data");
        stream.write_all(b"\r\n").expect("chunk trailer");
    }
    stream.write_all(b"0\r\n\r\n").expect("final chunk");
    stream.flush().expect("flush");
    let mut raw_resp = Vec::new();
    match stream.read_to_end(&mut raw_resp) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !raw_resp.is_empty() => {}
        Err(err) => panic!("read response: {err:?}"),
    }
    parse_resp(&raw_resp)
}

fn json_body(value: &serde_json::Value) -> Vec<u8> {
    value.to_string().into_bytes()
}

fn login(server: &Server, password: &str, xff: &str) -> Resp {
    server.request(
        "POST",
        "/api/login",
        &[("content-type", "application/json"), ("x-forwarded-for", xff)],
        Some(&json_body(&serde_json::json!({ "password": password }))),
    )
}

fn session_cookie(server: &Server, token: &str) -> String {
    let res = server.request("POST", "/api/session", &[("risu-auth", token)], None);
    assert_eq!(res.status, 200, "POST /api/session failed");
    let set_cookie = res.header("set-cookie").expect("set-cookie header").to_string();
    set_cookie
        .split(';')
        .next()
        .expect("cookie pair")
        .trim()
        .to_string()
}

/// HS256 JWT with a caller-chosen `exp`, signed with the server's own secret.
fn make_jwt(secret: &str, exp_secs: i64) -> String {
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let header = b64(br#"{"typ":"JWT","alg":"HS256"}"#);
    let payload = b64(format!("{{\"exp\":{exp_secs},\"iat\":{},\"token\":\"parity-test\"}}", exp_secs - 86_400).as_bytes());
    let signing_input = format!("{header}.{payload}");
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(signing_input.as_bytes());
    format!("{signing_input}.{}", b64(&mac.finalize().into_bytes()))
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[test]
fn test_auth_unset_reports_json_no_store_and_setup_code_required() {
    let server = Server::start("testauth", None);
    let res = server.request("GET", "/api/test_auth", &[], None);
    assert_eq!(res.status, 200);
    assert!(res.header("content-type").unwrap_or("").contains("application/json"), "content-type must be JSON");
    res.assert_no_store();
    let body = res.json();
    assert_eq!(body["status"], "unset");
    assert_eq!(body["setupCodeRequired"], true);
}

#[test]
fn set_password_setup_code_enrollment_and_secret_files() {
    let server = Server::start("setpw", None);
    let code = server.setup_code();

    // Missing setup code → 403.
    let missing = server.request(
        "POST",
        "/api/set_password",
        &[("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({ "password": "whatever" }))),
    );
    assert_eq!(missing.status, 403);
    assert!(missing.json()["error"].as_str().unwrap_or("").contains("setup code"));

    // Valid code but bad password shapes → 400 each.
    for bad in [
        serde_json::json!({}),
        serde_json::json!({ "password": "" }),
        serde_json::json!({ "password": "   " }),
        serde_json::json!({ "password": 12345 }),
    ] {
        let mut body = bad.as_object().expect("object").clone();
        body.insert("setupCode".into(), serde_json::json!(code));
        let res = server.request("POST", "/api/set_password", &[("content-type", "application/json")], Some(&json_body(&serde_json::Value::Object(body))));
        assert_eq!(res.status, 400, "bad password body {bad} must 400, got {}", res.status);
    }

    // Valid code + password → success, file created 0o600, code consumed.
    let ok = server.request(
        "POST",
        "/api/set_password",
        &[("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({ "password": "parity-pass", "setupCode": code }))),
    );
    assert_eq!(ok.status, 200);
    assert_eq!(ok.json()["status"], "success");
    let pw_path = server.save.path().join("__password");
    assert_eq!(fs::read_to_string(&pw_path).expect("__password"), "parity-pass");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&pw_path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    // Second call → 400 "already set"; stale code also gone.
    let again = server.request(
        "POST",
        "/api/set_password",
        &[("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({ "password": "x", "setupCode": code }))),
    );
    assert_eq!(again.status, 400);

    // test_auth now reports incorrect without credentials.
    let auth = server.request("GET", "/api/test_auth", &[], None);
    assert_eq!(auth.json()["status"], "incorrect");

    // server.cjs 1716-1735 parity: 0o600 __jwt_secret (64 random bytes hex)
    // and __instance_id exist in the save dir.
    let secret = server.jwt_secret();
    assert_eq!(secret.len(), 128, "jwt secret must be 64 random bytes as hex");
    assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(server.save.path().join("__jwt_secret")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let instance = fs::read_to_string(server.save.path().join("__instance_id")).expect("__instance_id");
    assert_eq!(instance.trim().len(), 36, "instance id must be a uuid");

    // Login with the new password works and answers with cache-control no-store.
    let login = login(&server, "parity-pass", "10.44.0.1");
    assert_eq!(login.status, 200);
    assert!(login.json()["token"].as_str().is_some());
    login.assert_no_store();
}

#[test]
fn login_and_token_refresh_no_store_and_expired_token_grace() {
    let server = Server::start("login", Some("parity-pass"));

    let bad_type = server.request(
        "POST",
        "/api/login",
        &[("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({ "password": 123 }))),
    );
    assert_eq!(bad_type.status, 400);
    bad_type.assert_no_store();

    let wrong = login(&server, "nope", "10.44.1.1");
    assert_eq!(wrong.status, 400);
    wrong.assert_no_store();

    let ok = login(&server, "parity-pass", "10.44.1.2");
    assert_eq!(ok.status, 200);
    assert_eq!(ok.json()["status"], "success");
    ok.assert_no_store();

    // token_refresh: expired JWTs honour max_expired_age_ms (15 min without
    // a session cookie). 20 minutes past expiry must be rejected with 401.
    let secret = server.jwt_secret();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let stale = make_jwt(&secret, now_secs - 20 * 60);
    let stale_res = server.request("POST", "/api/token/refresh", &[("risu-auth", stale.as_str())], None);
    assert_eq!(stale_res.status, 401, "JWT expired beyond the 15-minute grace must 401");
    assert!(stale_res.json()["error"].as_str().unwrap_or("").contains("Expired"));
    stale_res.assert_no_store();

    // 60 seconds past expiry stays inside the grace window → fresh token.
    let fresh = make_jwt(&secret, now_secs - 60);
    let fresh_res = server.request("POST", "/api/token/refresh", &[("risu-auth", fresh.as_str())], None);
    assert_eq!(fresh_res.status, 200, "JWT inside the grace window must refresh");
    assert!(fresh_res.json()["token"].as_str().is_some());
    fresh_res.assert_no_store();

    // A live session cookie widens the grace window to 7 days: a JWT that is
    // 2 days past expiry refreshes with the cookie but 401s without it.
    let relogin = server.request(
        "POST", "/api/login",
        &[("content-type", "application/json"), ("x-forwarded-for", "10.44.1.3")],
        Some(&json_body(&serde_json::json!({ "password": "parity-pass" }))),
    );
    let token2 = relogin.json()["token"].as_str().expect("token").to_string();
    let cookie = session_cookie(&server, &token2);
    let two_days = make_jwt(&secret, now_secs - 2 * 24 * 60 * 60);
    let without = server.request("POST", "/api/token/refresh", &[("risu-auth", two_days.as_str())], None);
    assert_eq!(without.status, 401, "2-day-old JWT without a cookie exceeds the 15-min window");
    let with_cookie = server.request("POST", "/api/token/refresh", &[("risu-auth", two_days.as_str()), ("cookie", cookie.as_str())], None);
    assert_eq!(with_cookie.status, 200, "session cookie must widen the grace window to 7 days");
}

#[test]
fn unauthenticated_bodies_over_1mib_get_clean_413_json() {
    let server = Server::start("bodylimit", Some("parity-pass"));

    // > 1 MiB with Content-Length: 413 JSON, readable without EPIPE.
    let mut body = String::from(r#"{"password":"parity-pass","pad":""#);
    body.push_str(&"x".repeat(1024 * 1024));
    body.push('"');
    body.push('}');
    let res = server.request(
        "POST",
        "/api/login",
        &[("content-type", "application/json")],
        Some(body.as_bytes()),
    );
    assert_eq!(res.status, 413, "unauthenticated {}-byte JSON body must 413", body.len());
    assert!(res.json()["error"].is_string(), "413 body must be JSON with an error");

    // Chunked (no Content-Length) must be capped while streaming too.
    let mut chunked_body = String::from(r#"{"password":"parity-pass","pad":""#);
    chunked_body.push_str(&"y".repeat(1024 * 1024 + 64 * 1024));
    chunked_body.push('"');
    chunked_body.push('}');
    let res = request_chunked(server.addr, "POST", "/api/login", &[("content-type", "application/json")], chunked_body.as_bytes(), 8192);
    assert_eq!(res.status, 413, "chunked {}-byte body must 413", chunked_body.len());
    assert!(res.json()["error"].is_string());

    // A valid JWT lifts the cap: > 1 MiB authenticated JSON reaches the
    // handler (200 here because the password is right).
    let token = {
        let login = login(&server, "parity-pass", "10.44.2.0");
        login.json()["token"].as_str().expect("token").to_string()
    };
    let mut big = String::from(r#"{"password":"parity-pass","pad":""#);
    big.push_str(&"z".repeat(2 * 1024 * 1024));
    big.push('"');
    big.push('}');
    let authed = server.request(
        "POST",
        "/api/login",
        &[("content-type", "application/json"), ("risu-auth", token.as_str())],
        Some(big.as_bytes()),
    );
    assert_eq!(authed.status, 200, "authenticated > 1 MiB JSON must not hit the 1 MiB cap");

    // A small unauthenticated body still flows to the handler normally.
    let small = login(&server, "parity-pass", "10.44.2.1");
    assert_eq!(small.status, 200);
}

#[test]
fn asset_headers_304_and_cross_origin_flush_rejection() {
    let server = Server::start("assets", Some("parity-pass"));
    let token = {
        let login = login(&server, "parity-pass", "10.44.3.0");
        login.json()["token"].as_str().expect("token").to_string()
    };
    let cookie = session_cookie(&server, &token);

    let write_asset = |key: &str, payload: &[u8]| {
        let path_hex = hex(key);
        let res = server.request(
            "POST",
            "/api/write",
            &[("risu-auth", token.as_str()), ("cookie", cookie.as_str()), ("file-path", path_hex.as_str()), ("content-type", "application/octet-stream")],
            Some(payload),
        );
        assert_eq!(res.status, 200, "write {key} failed: {:?}", String::from_utf8_lossy(&res.body));
    };
    write_asset("assets/hello.txt", b"hello-asset");
    write_asset("assets/xss.html", b"<script>alert(1)</script>");

    // Forbidden key outside the asset prefixes.
    let db_hex = hex("database/database.bin");
    let db_path = format!("/api/asset/{db_hex}");
    let res = server.request("GET", &db_path, &[("cookie", cookie.as_str())], None);
    assert_eq!(res.status, 403);

    let no_cookie = server.request("GET", &db_path, &[], None);
    assert_eq!(no_cookie.status, 401, "asset serving needs the session cookie");

    // assets/hello.txt → 200 with the immutable private profile.
    let hello_hex = hex("assets/hello.txt");
    let hello_path = format!("/api/asset/{hello_hex}");
    let res = server.request("GET", &hello_path, &[("cookie", cookie.as_str())], None);
    assert_eq!(res.status, 200);
    assert_eq!(res.body, b"hello-asset");
    let cache_control = res.header("cache-control").unwrap_or("");
    assert!(cache_control.contains("private") && cache_control.contains("max-age=31536000") && !cache_control.contains("public"), "cache-control: {cache_control}");
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));
    let csp = res.header("content-security-policy").unwrap_or("");
    assert!(csp.contains("default-src 'none'") && csp.contains("sandbox"), "csp: {csp}");
    let etag = res.header("etag").expect("etag header").to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "etag must be quoted: {etag}");

    // If-None-Match (quoted etag) → 304 with the same cache profile.
    let res = server.request("GET", &hello_path, &[("cookie", cookie.as_str()), ("if-none-match", etag.as_str())], None);
    assert_eq!(res.status, 304);
    let cache_control = res.header("cache-control").unwrap_or("");
    assert!(cache_control.contains("private") && cache_control.contains("max-age=31536000"), "304 cache-control: {cache_control}");
    assert_eq!(res.header("x-content-type-options"), Some("nosniff"));

    // assets/xss.html is never served as active HTML.
    let xss_hex = hex("assets/xss.html");
    let xss_path = format!("/api/asset/{xss_hex}");
    let res = server.request("GET", &xss_path, &[("cookie", cookie.as_str())], None);
    assert_eq!(res.status, 200);
    assert_eq!(res.header("content-type"), Some("application/octet-stream"));

    // /api/db/flush: session cookie (or risu-auth) accepted, cross-origin 403.
    let flush = |headers: &[(&str, &str)]| server.request("POST", "/api/db/flush", headers, None);
    let evil = flush(&[("cookie", cookie.as_str()), ("origin", "https://evil.example")]);
    assert_eq!(evil.status, 403, "mismatched Origin must be rejected");
    assert!(evil.json()["error"].as_str().unwrap_or("").contains("Cross-origin"));
    let cross_site = flush(&[("cookie", cookie.as_str()), ("sec-fetch-site", "cross-site")]);
    assert_eq!(cross_site.status, 403, "sec-fetch-site: cross-site must be rejected");
    let same_origin = format!("http://{addr}", addr = server.addr);
    let ok = flush(&[("cookie", cookie.as_str()), ("origin", same_origin.as_str())]);
    assert_eq!(ok.status, 200, "same-origin keepalive flush must succeed");
    assert_eq!(ok.json()["success"], true);
    let by_token = flush(&[("risu-auth", token.as_str())]);
    assert_eq!(by_token.status, 200);
}

#[test]
fn write_log_lands_in_logs_db_not_in_risuai_kv() {
    let save = TempDir::new("writelog");
    let db = pocketrisu_server::db::open_db(save.path()).expect("open db");
    let state = pocketrisu_server::state::AppState::new(std::sync::Arc::new(db), save.path().to_path_buf(), None);

    // Boot mints a 64-char hex setup code while no password exists.
    {
        let setup = state.setup_code.lock().unwrap();
        let (code, expires_at) = setup.as_ref().expect("setup code when password unset");
        assert_eq!(code.len(), 64);
        assert!(code.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(*expires_at > pocketrisu_server::state::now_ms());
    }

    pocketrisu_server::state::write_log(&state, 2, "parity probe message");
    assert!(state.db.kv_list("logs/").expect("kv list").is_empty(), "write_log must not pollute risuai.db KV");

    let conn = rusqlite::Connection::open(save.path().join("logs.db")).expect("open logs.db");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM logs WHERE message = ?1", ["parity probe message"], |row| row.get(0))
        .expect("count logs row");
    assert_eq!(count, 1, "write_log must persist into logs.db");

    // File-backed identifiers with the legacy KV mirror for Rust callers.
    let secret = fs::read_to_string(save.path().join("__jwt_secret")).expect("__jwt_secret");
    assert_eq!(secret.len(), 128);
    assert!(state.db.kv_get("jwtSecret").is_some());
    let instance = fs::read_to_string(save.path().join("__instance_id")).expect("__instance_id");
    assert_eq!(instance.trim().len(), 36);
    assert!(state.db.kv_get("instanceId").is_some());
}

#[test]
fn login_rate_limit_ignores_spoofed_xff_headers() {
    let server = Server::start("login-rl", Some("parity-pass"));
    for i in 1..=10 {
        let xff = format!("10.99.0.{i}");
        let res = login(&server, "wrong-password", &xff);
        assert_eq!(res.status, 400, "attempt #{i} with xff={xff} should fail auth, not rate limit");
        res.assert_no_store();
    }
    let blocked = login(&server, "parity-pass", "10.99.0.99");
    assert_eq!(blocked.status, 429, "attempt #11 must be rate-limited even with rotated X-Forwarded-For");
    blocked.assert_no_store();
    assert_eq!(blocked.json()["ratelimitLimit"], 10);
}

#[test]
fn termux_notify_rejects_non_loopback_peer_even_with_spoofed_xff() {
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt as _;

    let save = TempDir::new("termux-peer");
    fs::write(save.path().join("__password"), "parity-pass").unwrap();
    let db = pocketrisu_server::db::open_db(save.path()).expect("open db");
    let state = pocketrisu_server::state::AppState::new(std::sync::Arc::new(db), save.path().to_path_buf(), None);
    let secret = fs::read_to_string(save.path().join("__jwt_secret")).unwrap().trim().to_string();
    let token = pocketrisu_server::auth::create_server_jwt(&secret);
    let app = pocketrisu_server::routes::build_app(state);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (status, body) = rt.block_on(async move {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/termux-notify")
            .header("content-type", "application/json")
            .header("risu-auth", token)
            .header("x-forwarded-for", "127.0.0.1")
            .header("x-real-ip", "127.0.0.1")
            .body(axum::body::Body::from(r#"{"elapsedMs":500}"#))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo("203.0.113.9:12345".parse::<SocketAddr>().unwrap()));
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    });
    assert_eq!(status, 403, "body: {body}");
    assert!(body.contains("localhost only"), "body: {body}");
}
#[test]
fn delete_proxy_stream_job_requires_auth_and_ws_rejects_bad_auth_header() {
    let server = Server::start("proxy-job-sec", Some("parity-pass"));
    let del_unauth = server.request("DELETE", "/proxy-stream-jobs/nonexistent", &[], None);
    assert_eq!(del_unauth.status, 400, "DELETE without auth must fail: {:?}", String::from_utf8_lossy(&del_unauth.body));

    let bad_ws = server.request("GET", "/proxy-stream-jobs/nonexistent/ws?risu-auth=%0d%0a", &[], None);
    assert_eq!(bad_ws.status, 400, "invalid query auth header must 400 without panic");

    let health = server.request("GET", "/healthz", &[], None);
    assert_eq!(health.status, 200);
}

#[test]
fn test_auth_rejects_expired_jwt_and_auth_errors_match_node_strings() {
    let server = Server::start("auth-errors", Some("parity-pass"));
    let secret = server.jwt_secret();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let expired = make_jwt(&secret, now_secs - 60);

    let ta = server.request("GET", "/api/test_auth", &[("risu-auth", expired.as_str())], None);
    assert_eq!(ta.status, 200);
    assert_eq!(ta.json()["status"], "incorrect", "expired JWT must not pass test_auth");

    let missing = server.request("GET", "/api/read", &[], None);
    assert_eq!(missing.status, 400);
    assert_eq!(missing.json()["error"], "No auth header");

    let bad_sig = make_jwt("wrong-secret-for-invalid-signature-parity-test", now_secs + 60);
    let sig_res = server.request("GET", "/api/read", &[("risu-auth", bad_sig.as_str())], None);
    assert_eq!(sig_res.status, 400);
    assert_eq!(sig_res.json()["error"], "Invalid Signature");

    let exp_res = server.request("GET", "/api/read", &[("risu-auth", expired.as_str())], None);
    assert_eq!(exp_res.status, 401);
    assert_eq!(exp_res.json()["error"], "Token Expired");
}

#[test]
fn read_db_returns_etag_and_304_on_matching_if_none_match() {
    let server = Server::start("read-etag", Some("parity-pass"));
    let tok = login(&server, "parity-pass", "10.50.0.1")
        .json()["token"]
        .as_str()
        .expect("token")
        .to_string();

    let sess = server.request(
        "POST",
        "/api/session",
        &[("risu-auth", tok.as_str()), ("x-session-id", "sess-etag")],
        None,
    );
    assert_eq!(sess.status, 200);

    let db_bytes = pocketrisu_server::risu_save::encode_risu_save_legacy(&serde_json::json!({ "characters": [] }));
    let db_hex = hex("database/database.bin");
    let w = server.request(
        "POST",
        "/api/write",
        &[
            ("risu-auth", tok.as_str()),
            ("x-session-id", "sess-etag"),
            ("content-type", "application/octet-stream"),
            ("file-path", db_hex.as_str()),
        ],
        Some(&db_bytes),
    );
    assert_eq!(w.status, 200);

    let r1 = server.request(
        "GET",
        "/api/read",
        &[("risu-auth", tok.as_str()), ("file-path", db_hex.as_str())],
        None,
    );
    assert_eq!(r1.status, 200);
    let etag = r1.header("x-db-etag").expect("x-db-etag header").to_string();
    assert!(!etag.is_empty());

    let r2 = server.request(
        "GET",
        "/api/read",
        &[
            ("risu-auth", tok.as_str()),
            ("file-path", db_hex.as_str()),
            ("if-none-match", etag.as_str()),
        ],
        None,
    );
    assert_eq!(r2.status, 304, "matching If-None-Match must return 304 Not Modified");
    assert!(r2.body.is_empty());
}

#[test]
fn token_refresh_allows_stale_session_without_stealing_active_lock() {
    let server = Server::start("refresh-stale", Some("parity-pass"));
    let secret = server.jwt_secret();
    let tok = login(&server, "parity-pass", "10.51.0.1")
        .json()["token"]
        .as_str()
        .expect("token")
        .to_string();

    assert_eq!(
        server.request("POST", "/api/session", &[("risu-auth", tok.as_str()), ("x-session-id", "s1")], None).status,
        200
    );
    assert_eq!(
        server.request("POST", "/api/session/claim", &[("risu-auth", tok.as_str()), ("x-session-id", "s2")], None).status,
        200
    );

    let s1_before = server.request("GET", "/api/session/lock-status", &[("risu-auth", tok.as_str()), ("x-session-id", "s1")], None);
    let s2_before = server.request("GET", "/api/session/lock-status", &[("risu-auth", tok.as_str()), ("x-session-id", "s2")], None);
    assert_eq!(s1_before.json()["state"], "stale");
    assert_eq!(s2_before.json()["state"], "active");

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let grace_jwt = make_jwt(&secret, now_secs - 60);
    let refreshed = server.request(
        "POST",
        "/api/token/refresh",
        &[("risu-auth", grace_jwt.as_str()), ("x-session-id", "s1")],
        None,
    );
    assert_eq!(refreshed.status, 200, "token refresh must succeed even for stale session");
    assert!(refreshed.json()["token"].as_str().is_some());

    let s1_after = server.request("GET", "/api/session/lock-status", &[("risu-auth", tok.as_str()), ("x-session-id", "s1")], None);
    let s2_after = server.request("GET", "/api/session/lock-status", &[("risu-auth", tok.as_str()), ("x-session-id", "s2")], None);
    assert_eq!(s1_after.json()["state"], "stale");
    assert_eq!(s2_after.json()["state"], "active");
}

#[test]
fn termux_notify_rejects_loopback_peer_when_xff_present() {
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt as _;

    let save = TempDir::new("termux-loopback-xff");
    fs::write(save.path().join("__password"), "parity-pass").unwrap();
    let db = pocketrisu_server::db::open_db(save.path()).expect("open db");
    let state = pocketrisu_server::state::AppState::new(std::sync::Arc::new(db), save.path().to_path_buf(), None);
    let secret = fs::read_to_string(save.path().join("__jwt_secret")).unwrap().trim().to_string();
    let token = pocketrisu_server::auth::create_server_jwt(&secret);
    let app = pocketrisu_server::routes::build_app(state);

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (status, body) = rt.block_on(async move {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/termux-notify")
            .header("content-type", "application/json")
            .header("risu-auth", token)
            .header("x-forwarded-for", "127.0.0.1")
            .body(axum::body::Body::from(r#"{"elapsedMs":500}"#))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo("127.0.0.1:12345".parse::<SocketAddr>().unwrap()));
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    });
    assert_eq!(status, 403, "body: {body}");
    assert!(body.contains("localhost only"), "body: {body}");
}

#[test]
fn login_rate_limit_ignores_xff_and_test_auth_rejects_expired_jwt() {
    let server = Server::start("xff_rate", Some("parity-pass"));
    let secret = server.jwt_secret();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    // Expired JWT without a session cookie must NOT mint a fresh token via /api/test_auth.
    let expired = make_jwt(&secret, now_secs - 60);
    let test_res = server.request("GET", "/api/test_auth", &[("risu-auth", expired.as_str())], None);
    assert_eq!(test_res.status, 200);
    assert_eq!(test_res.json()["status"], "incorrect", "expired JWT must not re-mint via /api/test_auth");

    // 10 attempts with distinct spoofed X-Forwarded-For headers consume the single peer bucket; 11th 429s.
    for i in 0..10 {
        let spoof = format!("198.51.100.{i}");
        let res = login(&server, "wrong-pass", &spoof);
        assert_eq!(res.status, 400, "attempt {i} should reach password check");
    }
    let blocked = login(&server, "parity-pass", "203.0.113.250");
    assert_eq!(blocked.status, 429, "spoofed X-Forwarded-For must not bypass login rate limit");
}

#[test]
fn termux_notify_loopback_same_site_csrf_and_default_backup_ceiling() {
    let server = Server::start("hardening_wave", Some("parity-pass"));
    let token = {
        let res = login(&server, "parity-pass", "10.99.0.1");
        res.json()["token"].as_str().expect("token").to_string()
    };
    let cookie = session_cookie(&server, &token);

    let spoofed_notify = server.request(
        "POST",
        "/api/termux-notify",
        &[
            ("risu-auth", token.as_str()),
            ("x-forwarded-for", "127.0.0.1"),
            ("content-type", "application/json"),
        ],
        Some(b"{}"),
    );
    assert_eq!(spoofed_notify.status, 403);
    assert_eq!(spoofed_notify.json()["error"], "localhost only");

    let direct_notify = server.request(
        "POST",
        "/api/termux-notify",
        &[("risu-auth", token.as_str()), ("content-type", "application/json")],
        Some(b"{}"),
    );
    assert_eq!(direct_notify.status, 503);

    let same_site_flush = server.request(
        "POST",
        "/api/db/flush",
        &[("cookie", cookie.as_str()), ("sec-fetch-site", "same-site")],
        None,
    );
    assert_eq!(same_site_flush.status, 403);

    let same_site_refresh = server.request(
        "POST",
        "/api/token/refresh",
        &[("risu-auth", token.as_str()), ("cookie", cookie.as_str()), ("sec-fetch-site", "same-site")],
        None,
    );
    assert_eq!(same_site_refresh.status, 403);

    let same_site_test_auth = server.request(
        "GET",
        "/api/test_auth",
        &[("cookie", cookie.as_str()), ("sec-fetch-site", "same-site")],
        None,
    );
    assert_eq!(same_site_test_auth.status, 200);
    assert_eq!(same_site_test_auth.json()["status"], "incorrect");

    let asset_hex = hex("assets/hello.txt");
    let same_site_asset = server.request(
        "GET",
        &format!("/api/asset/{asset_hex}"),
        &[("cookie", cookie.as_str()), ("sec-fetch-site", "same-site")],
        None,
    );
    assert_eq!(same_site_asset.status, 403);

    let same_site_export = server.request(
        "GET",
        "/api/backup/export",
        &[("cookie", cookie.as_str()), ("sec-fetch-site", "same-site")],
        None,
    );
    assert_eq!(same_site_export.status, 403);

    let over_512m = 512u64 * 1024 * 1024 + 1;
    let prep = server.request(
        "POST",
        "/api/backup/import/prepare",
        &[("risu-auth", token.as_str()), ("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({ "size": over_512m }))),
    );
    assert_eq!(prep.status, 413, "oversized backup prepare must be rejected by default 512 MiB cap");
}

#[test]
fn wave2_kv_secret_isolation_inlay_validation_ws_query_and_file_modes() {
    let server = Server::start("wave2_hardening", Some("wave2-pass"));
    let token = {
        let res = login(&server, "wave2-pass", "10.99.0.1");
        res.json()["token"].as_str().expect("token").to_string()
    };
    let session_res = server.request("POST", "/api/session", &[("risu-auth", token.as_str())], None);
    assert_eq!(session_res.status, 200);

    let jwt_hex = hex("jwtSecret");
    let pw_hex = hex("clientPassword");
    let read_jwt = server.request("GET", "/api/read", &[("risu-auth", token.as_str()), ("file-path", jwt_hex.as_str())], None);
    assert_eq!(read_jwt.status, 403, "jwtSecret must not be readable via /api/read");

    let write_jwt = server.request(
        "POST",
        "/api/write",
        &[("risu-auth", token.as_str()), ("file-path", jwt_hex.as_str()), ("content-type", "application/octet-stream")],
        Some(b"attacker-secret"),
    );
    assert_eq!(write_jwt.status, 403, "jwtSecret must not be writable via /api/write");

    let patch_jwt = server.request(
        "POST",
        "/api/patch",
        &[("risu-auth", token.as_str()), ("file-path", jwt_hex.as_str()), ("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({ "patch": [], "expectedHash": "0" }))),
    );
    assert_eq!(patch_jwt.status, 403, "jwtSecret must not be patchable via /api/patch");

    let remove_pw = server.request("GET", "/api/remove", &[("risu-auth", token.as_str()), ("file-path", pw_hex.as_str())], None);
    assert_eq!(remove_pw.status, 403, "clientPassword must not be removable via /api/remove");

    let list_res = server.request("GET", "/api/list", &[("risu-auth", token.as_str())], None);
    assert_eq!(list_res.status, 200);
    let listed: Vec<String> = list_res.json()["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert!(!listed.iter().any(|k| k == "jwtSecret" || k == "clientPassword"));

    let bulk_read = server.request(
        "POST",
        "/api/assets/bulk-read",
        &[("risu-auth", token.as_str()), ("content-type", "application/json")],
        Some(&json_body(&serde_json::json!(["jwtSecret", "clientPassword"]))),
    );
    assert_eq!(bulk_read.status, 200);
    assert!(bulk_read.json().as_array().unwrap().is_empty());

    let bulk_write = server.request(
        "POST",
        "/api/assets/bulk-write",
        &[("risu-auth", token.as_str()), ("content-type", "application/json")],
        Some(&json_body(&serde_json::json!([{ "key": "jwtSecret", "value": "Zm9v" }]))),
    );
    assert_eq!(bulk_write.status, 400, "jwtSecret must be blocked in /api/assets/bulk-write");

    let bad_inlay_hex = hex("inlay/../escape");
    let bad_inlay = server.request(
        "POST",
        "/api/write",
        &[("risu-auth", token.as_str()), ("file-path", bad_inlay_hex.as_str()), ("content-type", "application/json")],
        Some(br#"{"type":"signature","ext":"txt","data":"hi"}"#),
    );
    assert_eq!(bad_inlay.status, 400);

    let bad_info_hex = hex("inlay_info/../escape");
    let bad_info = server.request(
        "POST",
        "/api/write",
        &[("risu-auth", token.as_str()), ("file-path", bad_info_hex.as_str()), ("content-type", "application/json")],
        Some(br#"{"ext":"png"}"#),
    );
    assert_eq!(bad_info.status, 400);

    let ws_bad_auth = server.request("GET", "/proxy-stream-jobs/nonexistent/ws?risu-auth=%0d%0a", &[], None);
    assert_ne!(ws_bad_auth.status, 500, "invalid header bytes in WS risu-auth query must not panic");

    let cwd = std::env::current_dir().unwrap();
    let traversal_target = cwd.join("nonexistent-dir").join("..").join("save");
    let backup_path_res = server.request(
        "PUT",
        "/api/backup/server/path",
        &[("risu-auth", token.as_str()), ("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({ "path": traversal_target.to_string_lossy() }))),
    );
    assert_eq!(backup_path_res.status, 400, "backup path traversal into managed save/ must be rejected");

    let masked = pocketrisu_server::logs::mask_sensitive(
        r#"{"risu-auth":"plain-secret-123"} risu-auth: header-secret-456 ?risu-auth=query-secret-789"#,
    );
    assert!(!masked.contains("plain-secret-123"), "JSON risu-auth must be masked: {masked}");
    assert!(!masked.contains("header-secret-456"), "header risu-auth must be masked: {masked}");
    assert!(!masked.contains("query-secret-789"), "query risu-auth must be masked: {masked}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for rel in ["risuai.db", "logs.db", "request-logs.db", "__sessions", "__jwt_secret", "__password"] {
            let p = server.save.path().join(rel);
            if p.exists() {
                let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{rel} must have 0600 permissions, got {mode:o}");
            }
        }
        let dist = TempDir::new("wave2_dist");
        let outside = server.save.path().join("outside-secret.txt");
        fs::write(&outside, "top-secret").unwrap();
        std::os::unix::fs::symlink(&outside, dist.path().join("escape.txt")).unwrap();
        let state = pocketrisu_server::state::AppState::new(
            std::sync::Arc::new(pocketrisu_server::db::open_db(server.save.path()).unwrap()),
            server.save.path().to_path_buf(),
            Some(dist.path().to_path_buf()),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        let status = rt.block_on(async {
            use tower::ServiceExt;
            let app = pocketrisu_server::routes::build_app(state);
            let req = axum::http::Request::builder()
                .method("GET")
                .uri("/escape.txt")
                .body(axum::body::Body::empty())
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        });
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "symlink inside dist/ pointing outside must not be served");
    }
}

#[test]
fn wave3_risusave_inlay_bounds_and_ws_frame_limits() {
    fn encode_block(block_type: u8, name: &str, content: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(block_type);
        out.push(0);
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(content.len() as u32).to_le_bytes());
        out.extend_from_slice(content.as_bytes());
        out
    }
    let mut payload = b"RISUSAVE\0".to_vec();
    payload.extend_from_slice(&encode_block(
        1,
        "root",
        r#"{"characters":[],"constructor":"polluted","prototype":"polluted","__proto__":"polluted","safeKey":1}"#,
    ));
    payload.extend_from_slice(&encode_block(
        6,
        "rem",
        r#"{"v":1,"type":2,"name":"../../etc/passwd"}"#,
    ));
    let mut resolver_called = false;
    let mut block_errors = Vec::new();
    let decoded = pocketrisu_server::risu_save::decode_risu_save_with(
        &payload,
        Some(&mut |_name: String, _ty: u8| {
            resolver_called = true;
            None
        }),
        &mut block_errors,
    )
    .expect("decode RisuSave");
    assert!(!resolver_called, "REMOTE path traversal name must never invoke resolver");
    let obj = decoded.as_object().expect("root object");
    assert!(!obj.contains_key("constructor"));
    assert!(!obj.contains_key("prototype"));
    assert!(!obj.contains_key("__proto__"));
    assert_eq!(obj.get("safeKey"), Some(&serde_json::json!(1)));

    let save = TempDir::new("wave3_inlay");
    let mut bomb_bmp = vec![0u8; 54];
    bomb_bmp[0] = 0x42;
    bomb_bmp[1] = 0x4d;
    bomb_bmp[2..6].copy_from_slice(&(54u32).to_le_bytes());
    bomb_bmp[10..14].copy_from_slice(&(54u32).to_le_bytes());
    bomb_bmp[14..18].copy_from_slice(&(40u32).to_le_bytes());
    bomb_bmp[18..22].copy_from_slice(&(60_000i32).to_le_bytes());
    bomb_bmp[22..26].copy_from_slice(&(60_000i32).to_le_bytes());
    bomb_bmp[26..28].copy_from_slice(&(1u16).to_le_bytes());
    bomb_bmp[28..30].copy_from_slice(&(24u16).to_le_bytes());
    pocketrisu_server::inlay::write_inlay_file(save.path(), "bomb1", "bmp", &bomb_bmp, None)
        .expect("write bomb inlay");
    assert!(
        pocketrisu_server::inlay::ensure_inlay_thumb(save.path(), "bomb1", 320).is_none(),
        "BMP exceeding max_image_width/height must be rejected before allocation"
    );

    let mut png_bytes = Vec::new();
    {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
    }
    pocketrisu_server::inlay::write_inlay_file(save.path(), "ok1", "png", &png_bytes, None)
        .expect("write ok inlay");
    let (_, version) = pocketrisu_server::inlay::ensure_inlay_thumb(save.path(), "ok1", 320)
        .expect("valid thumbnail should succeed");
    assert!(!version.is_empty(), "thumbnail version should be non-empty");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let thumb_path = pocketrisu_server::inlay::inlay_thumb_path(save.path(), "ok1", &version).unwrap();
        let mode = fs::metadata(&thumb_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "cached thumbnail must be 0600, got {mode:o}");
        fs::remove_file(&thumb_path).unwrap();
        let secret = save.path().join("outside-secret");
        fs::write(&secret, b"secret-bytes").unwrap();
        std::os::unix::fs::symlink(&secret, &thumb_path).unwrap();
        assert!(
            pocketrisu_server::inlay::ensure_inlay_thumb(save.path(), "ok1", 320).is_none(),
            "symlinked thumbnail cache file must be rejected"
        );
    }

    let server = Server::start("wave3_ws_cap", Some("parity-pass"));
    let token = login(&server, "parity-pass", "127.0.0.1")
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let _upstream_thread = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = upstream.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
    });
    let db_bytes = pocketrisu_server::risu_save::encode_risu_save_legacy(&serde_json::json!({
        "characters": [],
        "localNetworkMode": true,
        "forceReplaceUrl": format!("http://127.0.0.1:{upstream_port}/stream"),
    }));
    let cookie = session_cookie(&server, &token);
    let write_db = server.request(
        "POST",
        "/api/write",
        &[
            ("risu-auth", token.as_str()),
            ("cookie", cookie.as_str()),
            ("file-path", hex("database/database.bin").as_str()),
            ("content-type", "application/octet-stream"),
        ],
        Some(&db_bytes),
    );
    assert_eq!(write_db.status, 200);
    let create = server.request(
        "POST",
        "/proxy-stream-jobs",
        &[("risu-auth", token.as_str()), ("content-type", "application/json")],
        Some(&json_body(&serde_json::json!({
            "url": format!("http://127.0.0.1:{upstream_port}/stream"),
            "method": "GET"
        }))),
    );
    assert_eq!(create.status, 200, "create job: {:?}", String::from_utf8_lossy(&create.body));
    let job_id = create.json()["jobId"].as_str().unwrap().to_string();

    let mut ws = TcpStream::connect(server.addr).unwrap();
    ws.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
    let req = format!(
        "GET /proxy-stream-jobs/{job_id}/ws?risu-auth={token} HTTP/1.1\r\n\
         Host: 127.0.0.1:{}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
        server.addr.port()
    );
    ws.write_all(req.as_bytes()).unwrap();
    let mut hs_buf = [0u8; 1024];
    let n = ws.read(&mut hs_buf).unwrap();
    assert!(
        String::from_utf8_lossy(&hs_buf[..n]).starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols"
    );

    let big_len: u64 = 80 * 1024;
    let mut frame = Vec::with_capacity(14 + big_len as usize);
    frame.push(0x81);
    frame.push(0x80 | 127);
    frame.extend_from_slice(&big_len.to_be_bytes());
    frame.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    frame.resize(frame.len() + big_len as usize, 0x41);
    let _ = ws.write_all(&frame);

    let mut closed = false;
    let mut drain = [0u8; 4096];
    for _ in 0..8 {
        match ws.read(&mut drain) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(k) if k >= 2 && (drain[0] & 0x0f) == 0x08 => {
                closed = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => {
                closed = true;
                break;
            }
        }
    }
    assert!(closed, "oversized WS frame must trigger connection close");
    let health = server.request("GET", "/healthz", &[], None);
    assert_eq!(health.status, 200);
}

#[test]
fn proxy_rejects_crlf_and_invalid_risu_header_entries() {
    let server = Server::start("proxy-crlf", Some("parity-pass"));
    let token = login(&server, "parity-pass", "10.99.1.1")
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();

    for bad_header_json in [
        r#"{"X-Test":"ok\r\nX-Injected: yes"}"#,
        r#"{"Bad Header":"value"}"#,
        r#"{"X-Null":"a\u0000b"}"#,
    ] {
        let encoded = percent_encoding::utf8_percent_encode(
            bad_header_json,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        let res = server.request(
            "POST",
            "/proxy2",
            &[
                ("risu-auth", token.as_str()),
                ("risu-url", "https%3A%2F%2Fexample.com%2F"),
                ("risu-header", encoded.as_str()),
            ],
            Some(b"{}"),
        );
        assert_eq!(
            res.status, 400,
            "malicious risu-header {bad_header_json} must 400, got {}",
            res.status
        );
    }
}

#[cfg(unix)]
#[test]
fn backup_server_restore_rejects_symlink_and_truncated_import_fails_closed() {
    use std::os::unix::fs::symlink;

    let outside_dir = TempDir::new("outside-sym");
    let backups_tmp = TempDir::new("backups-sym");
    std::env::set_var("POCKETRISU_ALLOWED_BACKUP_ROOTS", backups_tmp.path());
    let server = Server::start("backup-sym-trunc", Some("parity-pass"));
    let token = login(&server, "parity-pass", "10.99.2.1")
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let cookie = session_cookie(&server, &token);

    let set_path = server.request(
        "PUT",
        "/api/backup/server/path",
        &[
            ("risu-auth", token.as_str()),
            ("cookie", cookie.as_str()),
            ("x-session-id", "test-session"),
            ("content-type", "application/json"),
        ],
        Some(&json_body(&serde_json::json!({
            "path": backups_tmp.path().to_string_lossy()
        }))),
    );
    assert_eq!(set_path.status, 200, "set backup path: {:?}", String::from_utf8_lossy(&set_path.body));

    let outside = outside_dir.path().join("outside-secret.bin");
    std::fs::write(&outside, b"not-a-backup").unwrap();
    let sym_name = "risu-backup-1700000000001.bin";
    symlink(&outside, backups_tmp.path().join(sym_name)).unwrap();

    let restore_sym = server.request(
        "POST",
        "/api/backup/server/restore",
        &[
            ("risu-auth", token.as_str()),
            ("cookie", cookie.as_str()),
            ("x-session-id", "test-session"),
            ("content-type", "application/json"),
        ],
        Some(&json_body(&serde_json::json!({ "filename": sym_name }))),
    );
    assert_eq!(
        restore_sym.status, 404,
        "symlink backup restore must 404, got {} ({})",
        restore_sym.status,
        String::from_utf8_lossy(&restore_sym.body)
    );

    let mut truncated = Vec::new();
    let name = b"database.risudat";
    truncated.extend_from_slice(&(name.len() as u32).to_le_bytes());
    truncated.extend_from_slice(name);
    let db_bytes = pocketrisu_server::risu_save::encode_risu_save_legacy(&serde_json::json!({
        "characters": [],
        "formatversion": 2
    }));
    truncated.extend_from_slice(&(db_bytes.len() as u32).to_le_bytes());
    truncated.extend_from_slice(&db_bytes);
    let tail_name = b"tail.png";
    truncated.extend_from_slice(&(tail_name.len() as u32).to_le_bytes());
    truncated.extend_from_slice(tail_name);
    truncated.extend_from_slice(&100u32.to_le_bytes());
    truncated.extend_from_slice(&[1, 2]);

    let import_trunc = server.request(
        "POST",
        "/api/backup/import",
        &[
            ("risu-auth", token.as_str()),
            ("cookie", cookie.as_str()),
            ("x-session-id", "test-session"),
            ("content-type", "application/octet-stream"),
        ],
        Some(&truncated),
    );
    assert_eq!(
        import_trunc.status, 400,
        "truncated trailing backup entry must 400, got {} ({})",
        import_trunc.status,
        String::from_utf8_lossy(&import_trunc.body)
    );
    assert_eq!(import_trunc.json()["code"], "BACKUP_TRUNCATED");
}

#[test]
fn wave5_log_cookie_masking_backup_cache_control_and_request_logs_wal_modes() {
    let masked = pocketrisu_server::logs::mask_sensitive(
        "Cookie: risu-session=sess-secret-111\nSet-Cookie: __Host-risu-session=sess-secret-222; HttpOnly\n{\"setupCode\":\"setup-secret-333\"}",
    );
    assert!(!masked.contains("sess-secret-111"), "risu-session must be masked: {masked}");
    assert!(!masked.contains("sess-secret-222"), "Set-Cookie must be masked: {masked}");
    assert!(!masked.contains("setup-secret-333"), "setupCode must be masked: {masked}");

    let server = Server::start("wave5_sec", Some("wave5-pass"));
    let token = {
        let res = login(&server, "wave5-pass", "10.99.0.5");
        res.json()["token"].as_str().expect("token").to_string()
    };
    let export_res = server.request("GET", "/api/backup/export", &[("risu-auth", token.as_str())], None);
    assert_eq!(export_res.status, 200);
    assert_eq!(export_res.header("cache-control"), Some("private, no-store"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for base in ["risuai.db", "logs.db", "request-logs.db", "model-jobs.db"] {
            for suffix in ["", "-wal", "-shm"] {
                let p = server.save.path().join(format!("{base}{suffix}"));
                if p.exists() {
                    let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "{base}{suffix} must have 0600 permissions, got {mode:o}");
                }
            }
        }
    }

    let mut bomb_png = vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a,
        0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    ];
    bomb_png.extend_from_slice(&20_000u32.to_be_bytes());
    bomb_png.extend_from_slice(&20_000u32.to_be_bytes());
    bomb_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    assert!(
        pocketrisu_server::inlay::decode_bounded_image(&bomb_png).is_none(),
        "oversized PNG dimensions must fail bounded image decode"
    );
}

#[test]
fn wave8_kv_reserved_prefixes_termux_cf_header_inlay_len_and_backup_path_boot_guard() {
    assert!(!pocketrisu_server::inlay::is_safe_inlay_id(&"a".repeat(201)));
    assert!(!pocketrisu_server::inlay::is_safe_inlay_id("bad\x7fid"));
    assert!(pocketrisu_server::inlay::is_safe_inlay_id(&"a".repeat(200)));

    let server = Server::start("wave8_sec", Some("wave8-pass"));
    let token = login(&server, "wave8-pass", "10.99.8.1")
        .json()["token"]
        .as_str()
        .expect("token")
        .to_string();

    for blocked in ["config/server-backup-path", "__import_stage/evil"] {
        let hex_key = hex(blocked);
        let write_res = server.request(
            "POST",
            "/api/write",
            &[
                ("risu-auth", token.as_str()),
                ("file-path", hex_key.as_str()),
                ("content-type", "application/octet-stream"),
            ],
            Some(b"/tmp/evil"),
        );
        assert_eq!(write_res.status, 400, "/api/write {blocked} must 400");

        let remove_res = server.request(
            "GET",
            "/api/remove",
            &[("risu-auth", token.as_str()), ("file-path", hex_key.as_str())],
            None,
        );
        assert_eq!(remove_res.status, 400, "/api/remove {blocked} must 400");

        let patch_res = server.request(
            "POST",
            "/api/patch",
            &[
                ("risu-auth", token.as_str()),
                ("file-path", hex_key.as_str()),
                ("content-type", "application/json"),
            ],
            Some(&json_body(&serde_json::json!({
                "patch": [{ "op": "add", "path": "/x", "value": 1 }],
                "expectedHash": "0"
            }))),
        );
        assert_eq!(patch_res.status, 400, "/api/patch {blocked} must 400");

        let bulk_res = server.request(
            "POST",
            "/api/assets/bulk-write",
            &[("risu-auth", token.as_str()), ("content-type", "application/json")],
            Some(&json_body(&serde_json::json!([{ "key": blocked, "value": "Zm9v" }]))),
        );
        assert_eq!(bulk_res.status, 400, "/api/assets/bulk-write {blocked} must 400");
    }

    let termux_res = server.request(
        "POST",
        "/api/termux-notify",
        &[
            ("risu-auth", token.as_str()),
            ("content-type", "application/json"),
            ("cf-connecting-ip", "203.0.113.10"),
        ],
        Some(b"{\"elapsedMs\":100}"),
    );
    assert_eq!(termux_res.status, 403, "cf-connecting-ip must be rejected as non-loopback");

    let tmp = TempDir::new("wave8-bpath");
    let db = std::sync::Arc::new(pocketrisu_server::db::open_db(tmp.path()).expect("open db"));
    db.kv_set("config/server-backup-path", b"relative/not-allowed").expect("seed relative path");
    let state = pocketrisu_server::state::AppState::new(db, tmp.path().to_path_buf(), None);
    let configured = state.backups_dir_config.blocking_lock().clone();
    assert!(configured.is_none(), "relative backup path must be rejected on boot: {configured:?}");
}

/// Node-parity regressions (hvboq/node-hardening): reserved keys, odd hex,
/// Windows reserved inlay ids, chat-content validation, request-log id and
/// stat clamping, manifest resolve limits, duplicate session claims, and
/// owner-only SQLite permissions.
#[test]
fn node_parity_reserved_keys_hex_inlay_chat_and_logs_hardening() {
    let server = Server::start("node-parity", Some("parity-pass"));
    let tok = login(&server, "parity-pass", "10.60.0.1").json()["token"].as_str().expect("token").to_string();
    let sess = server.request("POST", "/api/session", &[("risu-auth", tok.as_str()), ("x-session-id", "np-sess")], None);
    assert_eq!(sess.status, 200);
    let auth: [(&str, &str); 2] = [("risu-auth", tok.as_str()), ("x-session-id", "np-sess")];
    let with = |extra: &[(&'static str, String)]| -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = auth.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        v.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
        v
    };
    let req = |method: &str, path: &str, headers: &[(String, String)], body: Option<&[u8]>| {
        let refs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        server.request(method, path, &refs, body)
    };

    // Reserved prefixes are 400 on /api/write and /api/remove.
    for key in ["config/server-backup-path", "__import_stage/x"] {
        let h = with(&[("file-path", hex(key)), ("content-type", "application/octet-stream".into())]);
        assert_eq!(req("POST", "/api/write", &h, Some(b"/tmp/evil")).status, 400, "write {key}");
        let h = with(&[("file-path", hex(key))]);
        assert_eq!(req("GET", "/api/remove", &h, None).status, 400, "remove {key}");
    }
    // Non-DB /api/patch on a bulk-reserved prefix is 400.
    let h = with(&[("file-path", hex("database/dbbackup-1.bin")), ("content-type", "application/json".into())]);
    let patch_body = json_body(&serde_json::json!({ "patch": [], "expectedHash": "x" }));
    assert_eq!(req("POST", "/api/patch", &h, Some(&patch_body)).status, 400);

    // Odd-length hex keys are rejected instead of left-padded.
    let h = with(&[("file-path", "abc".into()), ("content-type", "application/octet-stream".into())]);
    assert_eq!(req("POST", "/api/write", &h, Some(b"x")).status, 400);
    assert_eq!(server.request("GET", "/api/read", &[("risu-auth", tok.as_str()), ("file-path", "abc")], None).status, 400);

    // "CON " (trailing space) is still the Windows CON device.
    for id in ["CON ", "CON .png", "a\u{7f}b"] {
        let h = with(&[("file-path", hex(&format!("inlay/{id}"))), ("content-type", "application/octet-stream".into())]);
        assert_eq!(req("POST", "/api/write", &h, Some(br#"{"data":"data:image/png;base64,AA=="}"#)).status, 400, "inlay id {id:?}");
    }
    // Invalid inlay_info JSON is 400, not a silent `{}` overwrite.
    let h = with(&[("file-path", hex("inlay_info/abc")), ("content-type", "application/octet-stream".into())]);
    assert_eq!(req("POST", "/api/write", &h, Some(b"{not json")).status, 400);

    // chat-content: a partial delta header is 409; a stub body is 400.
    let h = with(&[("x-chat-id", "chat-1".into()), ("x-chat-base-count", "2".into()), ("content-type", "application/json".into())]);
    let r = req("POST", "/api/chat-content/c1/0", &h, Some(br#"{"message":[]}"#));
    assert_eq!(r.status, 409, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.json()["code"], "CHAT_DELTA_BASE_MISMATCH");
    let h = with(&[("x-chat-id", "chat-1".into()), ("content-type", "application/json".into())]);
    assert_eq!(req("POST", "/api/chat-content/c1/0", &h, Some(br#"{"message":[],"_stub":true}"#)).status, 400);
    assert_eq!(req("POST", "/api/chat-content/c1/0", &h, Some(br#"{"name":"only"}"#)).status, 400);

    // request-logs: :id <= 0 is 400; huge token counts are clamped (no SUM overflow).
    assert_eq!(server.request("GET", "/api/request-logs/0", &[("risu-auth", tok.as_str())], None).status, 400);
    let entry = serde_json::json!({ "category": "llm", "source": "main", "url": "https://example.com/v1", "success": true, "inputTokens": 1e20 });
    for _ in 0..2 {
        let r = server.request("POST", "/api/request-logs", &[("risu-auth", tok.as_str()), ("content-type", "application/json")], Some(&json_body(&entry)));
        assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    }
    let usage = server.request("GET", "/api/request-logs/usage", &[("risu-auth", tok.as_str())], None);
    assert_eq!(usage.status, 200, "{}", String::from_utf8_lossy(&usage.body));

    // asset-manifests/resolve: negative maxDistance clamps instead of failing.
    let r = server.request(
        "POST",
        "/api/asset-manifests/resolve",
        &[("risu-auth", tok.as_str()), ("content-type", "application/json")],
        Some(br#"{"owners":[],"names":["hero.png"],"maxDistance":-5}"#),
    );
    assert_eq!(r.status, 200);

    // A session id may only be claimed once.
    let claim = |id: &str| server.request("POST", "/api/session/claim", &[("risu-auth", tok.as_str()), ("x-session-id", id)], None).status;
    assert_eq!(claim("np-claim"), 200);
    assert_eq!(claim("np-claim"), 409);

    // Owner-only SQLite files.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["risuai.db", "logs.db", "request-logs.db", "model-jobs.db"] {
            let path = server.save.path().join(name);
            if let Ok(meta) = fs::metadata(&path) {
                assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{name}");
            }
        }
    }
}

/// Wave 2: strict `/api/backup/import/prepare` size validation and
/// single-segment `inlay_thumb/` names in backup imports.
#[test]
fn backup_prepare_rejects_invalid_sizes_and_storage_key_segments() {
    let server = Server::start("prepare-size", Some("parity-pass"));
    let tok = login(&server, "parity-pass", "10.61.0.1").json()["token"].as_str().expect("token").to_string();
    let sess = server.request("POST", "/api/session", &[("risu-auth", tok.as_str()), ("x-session-id", "prep-sess")], None);
    assert_eq!(sess.status, 200);
    let headers = [("risu-auth", tok.as_str()), ("x-session-id", "prep-sess"), ("content-type", "application/json")];
    for bad in [r#"{"size":-1}"#, r#"{"size":true}"#, r#"{"size":"abc"}"#, r#"{"size":{}}"#] {
        let r = server.request("POST", "/api/backup/import/prepare", &headers, Some(bad.as_bytes()));
        assert_eq!(r.status, 400, "{bad}: {}", String::from_utf8_lossy(&r.body));
    }
    let ok = server.request("POST", "/api/backup/import/prepare", &headers, Some(br#"{"size":1024}"#));
    assert_eq!(ok.status, 200, "{}", String::from_utf8_lossy(&ok.body));

    assert!(pocketrisu_server::backups::resolve_backup_storage_key("inlay_thumb/.").is_err());
    assert!(pocketrisu_server::backups::resolve_backup_storage_key("inlay_meta/..").is_err());
    assert!(pocketrisu_server::backups::resolve_backup_storage_key("inlay_thumb/abc").is_ok());
}

#[test]
fn migrate_upload_corrupt_zip_and_non_string_path_return_400() {
    use std::io::{Cursor, Write as _};

    let server = Server::start("migrate-bad-inputs", Some("parity-pass"));
    let tok = login(&server, "parity-pass", "10.61.0.2").json()["token"].as_str().expect("token").to_string();
    let sess = server.request("POST", "/api/session", &[("risu-auth", tok.as_str()), ("x-session-id", "mig-sess")], None);
    assert_eq!(sess.status, 200);
    let json_hdrs = [("risu-auth", tok.as_str()), ("x-session-id", "mig-sess"), ("content-type", "application/json")];

    for (endpoint, body) in [
        ("/api/migrate/save-folder/scan", r#"{"path":123}"#),
        ("/api/migrate/save-folder/scan", r#"{"path":["not-string"]}"#),
        ("/api/migrate/save-folder/execute", r#"{"path":{"nested":true}}"#),
    ] {
        let resp = server.request("POST", endpoint, &json_hdrs, Some(body.as_bytes()));
        assert_eq!(resp.status, 400, "{endpoint} with {body} must return 400: {}", String::from_utf8_lossy(&resp.body));
    }

    // Craft a ZIP with unsupported compression method 99 in both local header and central directory.
    let mut zip_bytes = Vec::new();
    {
        let mut w = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        w.start_file("database.risudat", opts).unwrap();
        w.write_all(b"dummy").unwrap();
        w.finish().unwrap();
    }
    let lh = zip_bytes.windows(4).position(|w| w == b"PK\x03\x04").expect("local header");
    zip_bytes[lh + 8] = 99;
    zip_bytes[lh + 9] = 0;
    let cd = zip_bytes.windows(4).position(|w| w == b"PK\x01\x02").expect("central directory");
    zip_bytes[cd + 10] = 99;
    zip_bytes[cd + 11] = 0;

    let upload_hdrs = [("risu-auth", tok.as_str()), ("x-session-id", "mig-sess"), ("content-type", "application/zip")];
    let resp = server.request("POST", "/api/migrate/save-folder/upload", &upload_hdrs, Some(&zip_bytes));
    assert_eq!(resp.status, 400, "unsupported ZIP compression entry must return 400: {}", String::from_utf8_lossy(&resp.body));
}
