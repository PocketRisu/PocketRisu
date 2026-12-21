//! Proxy parity with the Node server: `server/node/hubProxy.test.ts`,
//! `server/node/securityHardening.test.ts` (161-235) and
//! `server/node/outbound-self-target.test.ts`.
//!
//! Every save dir is a temp dir and every upstream is a loopback mock, so the
//! repository's real 12.9 GB `./save` is never opened.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pocketrisu_server::proxy_stream::{extract_configured_local_origins, validate_outbound_target_with, SsrfPolicy};
use pocketrisu_server::risu_save::decode_risu_save;

const PASSWORD: &str = "proxy-parity-pass";
/// server.cjs `hubProxyFunc` answers 413 above express's 1mb limit.
const HUB_BODY_LIMIT: usize = 1024 * 1024;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

// ── Throwaway save dirs ──────────────────────────────────────────────────────

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "pocketrisu-proxy-parity-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ── Mock upstreams ───────────────────────────────────────────────────────────

#[derive(Clone)]
enum Mock {
    /// Stands in for the hub.
    Hub { outside: String },
    /// Stands in for anything that is not the hub: an internal service, a
    /// metadata endpoint…
    Outside,
    /// A local provider endpoint for /proxy2, able to redirect at the server.
    Echo,
}

struct MockServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    seen: Arc<Mutex<String>>,
    self_origin: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(kind: Mock) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock upstream");
        let addr = listener.local_addr().expect("mock upstream addr");
        listener.set_nonblocking(true).expect("nonblocking mock upstream");
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(String::new()));
        let self_origin = Arc::new(Mutex::new(String::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (t_hits, t_seen, t_self, t_stop) = (hits.clone(), seen.clone(), self_origin.clone(), stop.clone());
        let worker = thread::spawn(move || {
            while !t_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => serve(stream, &kind, &t_hits, &t_seen, &t_self),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });
        Self { addr, hits, seen, self_origin, stop, worker: Some(worker) }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin())
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// The request line, headers and body of the request the mock last served.
    fn seen(&self) -> String {
        self.seen.lock().unwrap().clone()
    }

    fn set_self_origin(&self, origin: &str) {
        *self.self_origin.lock().unwrap() = origin.to_string();
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock the pending accept() so the thread finishes before the dir goes.
        if let Ok(mut stream) = TcpStream::connect(self.addr) {
            let _ = stream.write_all(b"GET /shutdown HTTP/1.1\r\nHost: mock\r\n\r\n");
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn serve(mut stream: TcpStream, kind: &Mock, hits: &AtomicUsize, seen: &Mutex<String>, self_origin: &Mutex<String>) {
    // On macOS, accepted sockets inherit O_NONBLOCK from a non-blocking TcpListener.
    let _ = stream.set_nonblocking(false);
    let Some((request_line, header_dump, body)) = read_request(&mut stream) else { return };
    hits.fetch_add(1, Ordering::SeqCst);
    let path = request_line.split_whitespace().nth(1).unwrap_or("/").to_string();
    *seen.lock().unwrap() = format!("{request_line}\n{header_dump}BODY {}\n", String::from_utf8_lossy(&body));

    let (status, location, reply): (u16, Option<String>, Vec<u8>) = match kind {
        Mock::Hub { outside } => match path.as_str() {
            "/echo" => (200, None, b"echoed".to_vec()),
            "/redirect-out" => (302, Some(outside.clone()), Vec::new()),
            "/redirect-in" => (302, Some("/landed".to_string()), Vec::new()),
            "/landed" => (200, None, b"landed".to_vec()),
            "/a/b/c" | "/hub/realm/list" => (200, None, b"multi-segment".to_vec()),
            _ => (404, None, b"not found".to_vec()),
        },
        Mock::Outside => (200, None, b"internal-secret".to_vec()),
        Mock::Echo => match path.as_str() {
            "/redirect-self" => (302, Some(format!("{}/api/read", self_origin.lock().unwrap())), Vec::new()),
            "/redirect-metadata" => (302, Some("http://169.254.169.254/latest/meta-data/".to_string()), Vec::new()),
            "/no-content" => (204, None, Vec::new()),
            "/not-modified" => (304, None, Vec::new()),
            _ => (200, None, b"echo-ok".to_vec()),
        },
    };

    let reason = match status {
        200 => "OK",
        204 => "No Content",
        302 => "Found",
        304 => "Not Modified",
        404 => "Not Found",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    if let Some(location) = location {
        head.push_str(&format!("location: {location}\r\n"));
    }
    if status == 204 || status == 304 {
        head.push_str("connection: close\r\n\r\n");
    } else {
        head.push_str(&format!("content-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", reply.len()));
    }
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&reply);
    let _ = stream.flush();
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if find(&buf, b"\r\n\r\n").is_some() || buf.len() > 1 << 20 {
            break;
        }
    }
    let sep = find(&buf, b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..sep]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next()?.to_string();
    let mut dump = String::new();
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let name = name.trim().to_lowercase();
        if name == "content-length" {
            content_length = value.trim().parse().unwrap_or(0);
        }
        dump.push_str(&format!("{name}: {}\n", value.trim()));
    }
    // Drain the body so the client is never left writing into a closing socket.
    let mut body: Vec<u8> = buf[sep + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some((request_line, dump, body))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

// ── The server under test ────────────────────────────────────────────────────

struct PocketRisu {
    child: Child,
    addr: SocketAddr,
    token: String,
    dir: TempDir,
    log: Arc<Mutex<String>>,
}

impl PocketRisu {
    /// Boot the real server on a random loopback port against a throwaway save.
    fn start(label: &str, hub_url: Option<&str>, local_provider_port: Option<u16>) -> Self {
        let dir = TempDir::new(label);
        let save = dir.0.join("save");
        fs::create_dir_all(&save).expect("create save dir");
        fs::write(save.join("__password"), PASSWORD).expect("write __password");
        if let Some(port) = local_provider_port {
            // Local Network Mode on, naming exactly one local endpoint.
            let blob = format!(r#"{{"characters":[],"localNetworkMode":true,"forceReplaceUrl":"http://127.0.0.1:{port}/echo"}}"#);
            let db = pocketrisu_server::db::open_db(&save).expect("open save db");
            db.kv_set(pocketrisu_server::db::DB_BLOB_KEY, blob.as_bytes()).expect("seed database.bin");
        }

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pocketrisu-server"));
        cmd.args(["--port", "0", "--save"])
            .arg(&save)
            .current_dir(dir.0.clone())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(hub_url) = hub_url {
            cmd.env("POCKETRISU_HUB_URL", hub_url);
        }
        let mut child = cmd.spawn().expect("spawn pocketrisu-server");
        let stderr = child.stderr.take().expect("capture stderr");
        let log = Arc::new(Mutex::new(String::new()));
        {
            let log = log.clone();
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    log.lock().unwrap().push_str(&line);
                    log.lock().unwrap().push('\n');
                }
            });
        }
        let stdout = child.stdout.take().expect("capture stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(rest) = line.strip_prefix("listening on http://") {
                    if let Ok(addr) = rest.trim().parse::<SocketAddr>() {
                        let _ = tx.send(addr);
                    }
                }
            }
        });
        let addr = rx.recv_timeout(Duration::from_secs(30)).expect("server never reported a listen address");
        let mut server = Self { child, addr, token: String::new(), dir, log: log.clone() };
        let token = server.login();
        server.token = token;
        server
    }

    fn login(&mut self) -> String {
        let body = format!(r#"{{"password":"{PASSWORD}"}}"#);
        let reply = self.request("POST", "/api/login", &[("content-type", "application/json")], body.as_bytes());
        assert_eq!(reply.status, 200, "login failed: {:?}\nserver log:\n{}", text(&reply), self.log.lock().unwrap());
        json_field(&text(&reply), "token").expect("login token")
    }

    fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        self.request("GET", path, headers, b"")
    }

    /// POST /proxy2 with a valid token and the target in `risu-url`.
    fn proxy2(&self, target: &str, extra: &[(&str, &str)]) -> Reply {
        let encoded = pct_encode(target);
        let mut headers: Vec<(&str, &str)> = vec![("risu-auth", self.token.as_str()), ("risu-url", encoded.as_str())];
        headers.extend_from_slice(extra);
        self.request("POST", "/proxy2", &headers, b"ping")
    }

    fn post_json(&self, path: &str, body: &str) -> Reply {
        self.request("POST", path, &[("risu-auth", self.token.as_str()), ("content-type", "application/json")], body.as_bytes())
    }

    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        http_request(self.addr, method, path, headers, body)
    }
}

impl Drop for PocketRisu {
    fn drop(&mut self) {
        let _ = &self.dir; // the throwaway save dir outlives the server process
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── A small enough HTTP/1.1 client ───────────────────────────────────────────

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn text(reply: &Reply) -> String {
    String::from_utf8_lossy(&reply.body).to_string()
}

fn http_request(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect to server");
    let mut reader = stream.try_clone().expect("clone socket");
    // Read on its own thread: an oversized body the server refuses to drain would
    // otherwise leave the write below blocked forever.
    let reader_thread = thread::spawn(move || {
        let _ = reader.set_read_timeout(Some(Duration::from_secs(20)));
        let mut raw = Vec::new();
        let _ = reader.read_to_end(&mut raw);
        raw
    });
    let mut writer = stream;
    let _ = writer.set_write_timeout(Some(Duration::from_secs(5)));
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nconnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if method != "GET" && method != "HEAD" && !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-length")) {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let _ = writer.write_all(head.as_bytes());
    let _ = writer.write_all(body);
    // No half-close here: hyper drops the response of a client that stops
    // writing before the answer is on the wire.
    let _ = writer.flush();
    let raw = reader_thread.join().expect("reader thread");
    parse_reply(&raw)
}

fn parse_reply(raw: &[u8]) -> Reply {
    let Some(sep) = find(raw, b"\r\n\r\n") else {
        // Status 0 means "the socket closed before answering"; callers print it.
        return Reply { status: 0, headers: Vec::new(), body: raw.to_vec() };
    };
    let head = String::from_utf8_lossy(&raw[..sep]).to_string();
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("status code in {status_line:?}"))
        .parse()
        .expect("numeric status code");
    let mut headers = Vec::new();
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_lowercase();
            if name == "transfer-encoding" && value.trim().eq_ignore_ascii_case("chunked") {
                chunked = true;
            }
            headers.push((name, value.trim().to_string()));
        }
    }
    let body = &raw[sep + 4..];
    Reply { status, headers, body: if chunked { dechunk(body) } else { body.to_vec() } }
}

fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let end = find(rest, b"\r\n").unwrap_or_else(|| panic!("truncated chunk size line"));
        let size_line = String::from_utf8_lossy(&rest[..end]).to_string();
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16)
            .unwrap_or_else(|err| panic!("bad chunk size {size_line:?}: {err}"));
        if size == 0 {
            return out;
        }
        let start = end + 2;
        assert!(start + size <= rest.len(), "truncated chunk body");
        out.extend_from_slice(&rest[start..start + size]);
        rest = &rest[start + size + 2..];
    }
}

fn json_field(body: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{key}\":\"");
    let start = body.find(&pattern)? + pattern.len();
    let end = body[start..].find('"')?;
    Some(body[start..start + end].to_string())
}

fn pct_encode(raw: &str) -> String {
    raw.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

// ── /hub-proxy (server/node/hubProxy.test.ts) ────────────────────────────────

#[test]
fn hub_proxy_only_talks_to_the_hub() {
    let outside = MockServer::start(Mock::Outside);
    let hub = MockServer::start(Mock::Hub { outside: outside.url("/secret") });
    let server = PocketRisu::start("hub", Some(&hub.origin()), None);

    // A client-supplied node path is a hint, not a target the proxy may fetch.
    let reply = server.get("/hub-proxy/echo", &[("x-risu-node-path", pct_encode(&outside.url("/secret")).as_str())]);
    assert_eq!(reply.status, 200);
    assert_eq!(text(&reply), "echoed");
    let seen = hub.seen();
    assert!(seen.starts_with("GET /echo "), "hub must be asked for /echo: {seen}");
    assert!(!seen.contains("x-risu-node-path"), "the node path hint must not be forwarded: {seen}");
    assert_eq!(outside.hits(), 0, "only the hub may be fetched");

    // The browser's credentials for this server stay on this server.
    let reply = server.get(
        "/hub-proxy/echo",
        &[("cookie", "risu-session=local-session"), ("risu-auth", "local-token"), ("x-risuai-info", "kept")],
    );
    assert_eq!(reply.status, 200);
    let seen = hub.seen();
    assert!(!seen.contains("cookie"), "the session cookie must not reach the hub: {seen}");
    assert!(!seen.contains("risu-auth"), "the local token must not reach the hub: {seen}");
    assert!(seen.contains("x-risuai-info: kept"), "the hub's own headers survive: {seen}");
    assert!(seen.contains(&format!("origin: {}", hub.origin())), "the hub must see the hub origin: {seen}");

    // Multi-segment hub paths must survive routing: axum's `{rest}` binds one
    // segment only, so /hub-proxy/hub/realm/list used to answer 404.
    for path in ["/hub-proxy/a/b/c", "/hub-proxy/hub/realm/list"] {
        let reply = server.get(path, &[]);
        assert_eq!(reply.status, 200, "{path} must reach the hub");
        assert_eq!(text(&reply), "multi-segment");
        assert!(hub.seen().starts_with(&format!("GET {} ", &path["/hub-proxy".len()..])), "hub saw {:?}", hub.seen());
    }

    // /hub-proxy bodies are bound at 1 MiB, not 2 GiB: the announced size alone
    // refuses the request, so the body never reaches the hub.
    let reply = server.request("POST", "/hub-proxy/echo", &[("content-length", &format!("{}", HUB_BODY_LIMIT + 1))], b"x");
    assert_eq!(reply.status, 413);
    assert!(text(&reply).contains("request entity too large"), "body: {:?}", text(&reply));
    assert_eq!(hub.hits(), 4, "the oversized request must never reach the hub");
}

#[test]
fn hub_proxy_keeps_redirects_on_the_hub() {
    let outside = MockServer::start(Mock::Outside);
    let hub = MockServer::start(Mock::Hub { outside: outside.url("/secret") });
    let server = PocketRisu::start("hub-redirect", Some(&hub.origin()), None);

    let reply = server.get("/hub-proxy/redirect-out", &[]);
    assert_eq!(reply.status, 502);
    assert!(text(&reply).contains("Hub redirected to a different origin"), "body: {:?}", text(&reply));
    assert!(!reply.headers.iter().any(|(name, _)| name == "location"), "the hub's location must not leak to the browser");
    assert_eq!(outside.hits(), 0, "the redirect target must never be fetched");

    let reply = server.get("/hub-proxy/redirect-in", &[]);
    assert_eq!(reply.status, 200);
    assert_eq!(text(&reply), "landed", "a redirect that stays on the hub is followed");
}

// ── /proxy2 (server/node/securityHardening.test.ts 161-235) ─────────────────

#[test]
fn proxy2_gates_local_targets_on_the_database() {
    let configured = MockServer::start(Mock::Echo);
    let unconfigured = MockServer::start(Mock::Echo);
    let server = PocketRisu::start("proxy2", None, Some(configured.port()));

    for (label, target) in [
        ("a malformed percent-encoded url", "%E0%A4%A"),
        ("a non-http scheme", "data:text/plain,hello"),
        ("the cloud metadata address", "http://[::ffff:100.100.100.200]/"),
        ("this server's own address", &format!("http://[::ffff:127.0.0.1]:{}/api/read", server.addr.port())),
        ("a local endpoint the database does not name", &unconfigured.url("/echo")),
    ] {
        let encoded = pct_encode(target);
        let headers: Vec<(&str, &str)> = vec![("risu-auth", server.token.as_str()), ("risu-url", encoded.as_str())];
        let reply = server.request("POST", "/proxy2", &headers, b"ping");
        assert_eq!(reply.status, 400, "{label} must be refused: {:?}", text(&reply));
    }
    assert_eq!(unconfigured.hits(), 0, "a refused target must never be connected to");

    // /proxy is default-deny: the Local Network Mode allowlist belongs to /proxy2.
    let encoded = pct_encode(&configured.url("/echo"));
    let reply = server.request("POST", "/proxy", &[("risu-auth", server.token.as_str()), ("risu-url", encoded.as_str())], b"ping");
    assert_eq!(reply.status, 400, "/proxy must not use the local allowlist: {:?}", text(&reply));
    assert_eq!(configured.hits(), 0, "/proxy must not connect to a local target");

    // The endpoint database.bin names is reachable, and the browser's
    // credentials stay home.
    let reply = server.proxy2(
        &configured.url("/echo"),
        &[("cookie", "secret=leak-me; risu-session=leak-session"), ("x-risuai-info", "kept")],
    );
    assert_eq!(reply.status, 200, "body: {:?}", text(&reply));
    assert_eq!(text(&reply), "echo-ok");
    let seen = configured.seen();
    assert!(seen.starts_with("POST /echo "), "the upstream call is a POST: {seen}");
    assert!(seen.contains("BODY ping"), "the request body is forwarded: {seen}");
    assert!(!seen.contains("risu-auth"), "risu-auth must not be forwarded: {seen}");
    assert!(!seen.contains("cookie"), "the session cookie must not be forwarded: {seen}");
    assert!(seen.contains("x-risuai-info: kept"), "ordinary headers are forwarded: {seen}");
}

#[test]
fn proxy2_blocks_unsafe_redirect_targets() {
    let provider = MockServer::start(Mock::Echo);
    let server = PocketRisu::start("proxy2-redirect", None, Some(provider.port()));
    provider.set_self_origin(&format!("http://{}", server.addr));

    for (path, target) in [
        ("/redirect-self", "this server's own listening port"),
        ("/redirect-metadata", "the cloud metadata address"),
    ] {
        let reply = server.proxy2(&provider.url(path), &[]);
        assert_eq!(reply.status, 502, "a redirect to {} must be refused: {:?}", target, text(&reply));
    }
}

#[test]
fn proxy_stream_jobs_revalidate_their_target() {
    let provider = MockServer::start(Mock::Echo);
    let server = PocketRisu::start("jobs", None, Some(provider.port()));

    // database.bin allows 127.0.0.1:<provider>, not ourselves.
    let reply = server.post_json("/proxy-stream-jobs", &format!(r#"{{"url":"http://127.0.0.1:{}/api/read","method":"GET"}}"#, server.addr.port()));
    assert_eq!(reply.status, 400);
    assert!(text(&reply).contains("Disallowed target URL"), "body: {:?}", text(&reply));

    let reply = server.post_json(
        "/proxy-stream-jobs",
        &format!(r#"{{"url":"{}","method":"POST","bodyBase64":"cGluZw=="}}"#, provider.url("/echo")),
    );
    assert_eq!(reply.status, 200, "body: {:?}", text(&reply));
    assert!(text(&reply).contains("jobId"), "body: {:?}", text(&reply));

    // Unauthenticated DELETE /proxy-stream-jobs/:id must be rejected.
    let unauth_del = server.request("DELETE", "/proxy-stream-jobs/nonexistent", &[], b"");
    assert_eq!(unauth_del.status, 400, "unauthenticated stream-job delete must fail auth");

    // X-SERVER-REGISTER is stripped before forwarding to non-allowlisted / plain-HTTP targets.
    let reg = server.proxy2(&provider.url("/echo"), &[("authorization", "X-SERVER-REGISTER")]);
    assert_eq!(reg.status, 200, "body: {:?}", text(&reg));
    assert!(!text(&reg).to_lowercase().contains("x-server-register"), "X-SERVER-REGISTER leaked: {:?}", text(&reg));
}

// ── validateOutboundTargetUrl (server/node/outbound-self-target.test.ts) ─────

#[test]
fn self_targets_on_the_listening_port_are_refused() {
    let interfaces: Vec<IpAddr> = ["10.1.2.3", "2001:db8::1234"].iter().filter_map(|host| host.parse().ok()).collect();
    let allow: std::collections::HashSet<String> = [
        "http://10.1.2.3:6001",
        "http://[::ffff:10.1.2.3]:6001",
        "http://[2001:db8::1234]:6001",
        "http://127.0.0.1:6001",
        "http://model.example:6001",
        "http://10.1.2.3:6002",
    ]
    .iter()
    .map(|origin| origin.to_string())
    .collect();

    // Local Network Mode allows all of these origins, yet every one of them is
    // this machine answering on its own port.
    for url in [
        "http://10.1.2.3:6001/",
        "http://[::ffff:10.1.2.3]:6001/",
        "http://[2001:db8::1234]:6001/",
        "http://127.0.0.1:6001/",
    ] {
        let policy = SsrfPolicy { allow_private_origins: &allow, self_port: 6001, redirect_hop: false };
        let err = validate_outbound_target_with(url, &policy, &[], &interfaces)
            .expect_err(&format!("{url} is our own address on our own port"));
        assert_eq!(err.status.as_u16(), 400, "{url}");
    }

    // A name that resolves partly onto this machine is refused on either hop,
    // with the status that hop answers.
    let mixed: Vec<IpAddr> = ["203.0.113.8", "::ffff:10.1.2.3"].iter().filter_map(|host| host.parse().ok()).collect();
    for (redirect_hop, status) in [(false, 400u16), (true, 502)] {
        let policy = SsrfPolicy { allow_private_origins: &allow, self_port: 6001, redirect_hop };
        let err = validate_outbound_target_with("http://model.example:6001/", &policy, &mixed, &interfaces)
            .expect_err("one resolved address on the listening port blocks the whole name");
        assert_eq!(err.status.as_u16(), status);
    }

    let external: Vec<IpAddr> = vec!["203.0.113.8".parse().expect("ip")];
    let policy = SsrfPolicy { allow_private_origins: &allow, self_port: 6001, redirect_hop: false };
    assert!(validate_outbound_target_with("http://model.example:6001/", &policy, &external, &interfaces).is_ok());
    assert!(validate_outbound_target_with("http://10.1.2.3:6002/", &policy, &[], &interfaces).is_ok());
}

#[test]
fn targets_outside_the_policy_are_refused() {
    let none = std::collections::HashSet::new();
    let strict = SsrfPolicy { allow_private_origins: &none, self_port: 0, redirect_hop: false };
    let refused = [
        "",
        "not a url",
        "data:text/plain,hello",
        "http://user:pass@10.1.2.3:6002/",
        "http://10.1.2.3:6002/",
        "http://litellm:4000/",
        "http://169.254.169.254/latest/meta-data/",
        "http://169.254.170.2/",
        "http://[::ffff:100.100.100.200]/",
        "http://[fd00:ec2::254]/",
        "http://metadata.google.internal/",
        "http://metadata.goog/",
    ];
    for url in refused {
        let err = validate_outbound_target_with(url, &strict, &[], &[]).expect_err(&format!("{url} must be refused"));
        assert_eq!(err.status.as_u16(), 400, "{url}");
    }
    let public: Vec<IpAddr> = vec!["93.184.216.34".parse().expect("ip")];
    assert!(validate_outbound_target_with("http://example.com/", &strict, &public, &[]).is_ok());
}

#[test]
fn local_network_mode_unlocks_only_configured_origins() {
    let db = decode_risu_save(
        br#"{"localNetworkMode":true,"forceReplaceUrl":"http://127.0.0.1:1234/echo","ollamaURL":"http://10.0.0.5:11434","koboldURL":"not a url","voicevoxUrl":"http://127.0.0.1:50021","webUiUrl":"http://[::ffff:169.254.169.254]/","comfyUiUrl":"http://127.0.0.1:8188","oaiTTSConfig":{"baseURL":"http://192.168.0.7:5000"},"customModels":[{"url":"http://172.16.0.9:8080/v1"}],"botPresets":[{"koboldURL":"http://10.9.9.9:5001"}]}"#,
    )
    .expect("decode database.bin");
    let origins = extract_configured_local_origins(&db, 8188);
    let mut joined: Vec<&String> = origins.iter().collect();
    joined.sort();
    let joined = joined.iter().map(|origin| origin.as_str()).collect::<Vec<_>>().join(" ");

    assert!(joined.contains("http://127.0.0.1:1234"), "joined: {joined}");
    assert!(joined.contains("http://10.0.0.5:11434"), "joined: {joined}");
    assert!(joined.contains("http://127.0.0.1:50021"), "joined: {joined}");
    assert!(joined.contains("http://192.168.0.7:5000"), "joined: {joined}");
    assert!(joined.contains("http://172.16.0.9:8080"), "joined: {joined}");
    assert!(joined.contains("http://10.9.9.9:5001"), "joined: {joined}");
    assert!(!joined.contains("169.254.169.254"), "metadata is never an allowed origin: {joined}");
    assert!(!joined.contains("8188"), "our own listening port may not be allowlisted: {joined}");
    assert!(!joined.contains("not a url"), "a value that is not a url is skipped: {joined}");

    let off = decode_risu_save(br#"{"forceReplaceUrl":"http://127.0.0.1:1234/echo"}"#).expect("decode database.bin");
    assert!(extract_configured_local_origins(&off, 0).is_empty(), "Local Network Mode off allows no local origin");
}

#[test]
fn proxy2_passes_bodyless_204_and_304_for_post_and_get() {
    let echo = MockServer::start(Mock::Echo);
    let server = PocketRisu::start("proxy-no-body", None, Some(echo.port()));

    for (method, path, expected_status) in [
        ("POST", "/no-content", 204u16),
        ("GET", "/no-content", 204),
        ("GET", "/not-modified", 304),
    ] {
        let before = echo.hits();
        let target = pct_encode(&echo.url(path));
        let mut headers = vec![("risu-auth", server.token.as_str()), ("risu-url", target.as_str())];
        let body: &[u8] = if method == "POST" {
            headers.push(("content-type", "application/json"));
            br#"{"hello":"world"}"#
        } else {
            b""
        };
        let reply = server.request(method, "/proxy2", &headers, body);
        assert_eq!(reply.status, expected_status, "{method} {path}: {:?}", text(&reply));
        assert!(reply.body.is_empty(), "{method} {path} returned body: {:?}", text(&reply));
        assert!(
            !reply.headers.iter().any(|(k, v)| k == "transfer-encoding" && v.eq_ignore_ascii_case("chunked")),
            "{method} {path} unexpectedly sent chunked encoding: {:?}",
            reply.headers
        );
        assert_eq!(echo.hits(), before + 1);
    }
}

#[test]
fn ssrf_blocks_ipv4_translated_imds_trailing_dot_and_non_http_without_dns() {
    let mut allow = std::collections::HashSet::new();
    allow.insert("http://localhost:11434".to_string());
    let strict = SsrfPolicy { allow_private_origins: &allow, self_port: 0, redirect_hop: false };

    let err = validate_outbound_target_with("http://[::ffff:0:169.254.169.254]/latest", &strict, &[], &[])
        .expect_err("::ffff:0:169.254.169.254 must be blocked");
    assert_eq!(err.status.as_u16(), 400);

    let err = validate_outbound_target_with("http://localhost.:11434/api", &strict, &[], &[])
        .expect_err("trailing-dot localhost must not match allowlist");
    assert_eq!(err.status.as_u16(), 400);

    let priv_ips: Vec<IpAddr> = vec!["127.0.0.1".parse().unwrap()];
    let err = validate_outbound_target_with("http://rebind.example.:8080/v1", &strict, &priv_ips, &[])
        .expect_err("trailing-dot domain resolving to loopback must be blocked");
    assert_eq!(err.status.as_u16(), 400);

    let pub_ips: Vec<IpAddr> = vec!["93.184.216.34".parse().unwrap()];
    let validated = validate_outbound_target_with("http://rebind.example.:8080/v1", &strict, &pub_ips, &[])
        .expect("public trailing-dot target allowed with pinned public IP");
    assert_eq!(validated.url.host_str(), Some("rebind.example"));
    assert!(validated.build_pinned_client(None, false).is_ok());

    let rt = tokio::runtime::Runtime::new().unwrap();
    let err = rt
        .block_on(pocketrisu_server::proxy_stream::validate_outbound_target_url(
            "ftp://nonexistent.invalid./file",
            &strict,
        ))
        .expect_err("ftp scheme must be rejected before DNS");
    assert_eq!(err.status.as_u16(), 400);
}

#[test]
fn proxy2_preserves_gzip_content_encoding_and_honors_short_timeout() {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(b"hello-compressed-upstream-body").unwrap();
    let gzipped = enc.finish().unwrap();
    let gzipped_srv = gzipped.clone();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let Some((req_line, _, _)) = read_request(&mut s) else { continue };
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/gzip" {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            gzipped_srv.len()
                        );
                        let _ = s.write_all(head.as_bytes());
                        let _ = s.write_all(&gzipped_srv);
                    } else if path == "/slow" {
                        thread::sleep(Duration::from_millis(800));
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow");
                    }
                    let _ = s.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let server = PocketRisu::start("proxy-gzip-timeout", None, Some(addr.port()));

    let gz_url = pct_encode(&format!("http://{addr}/gzip"));
    let gz_reply = server.request(
        "GET",
        "/proxy2",
        &[("risu-auth", server.token.as_str()), ("risu-url", gz_url.as_str())],
        b"",
    );
    assert_eq!(gz_reply.status, 200);
    assert!(
        gz_reply.headers.iter().any(|(k, v)| k == "content-encoding" && v.eq_ignore_ascii_case("gzip")),
        "Content-Encoding: gzip must be preserved intact: {:?}",
        gz_reply.headers
    );
    assert_eq!(gz_reply.body, gzipped, "gzip bytes must arrive uncorrupted");

    let slow_url = pct_encode(&format!("http://{addr}/slow"));
    let started = std::time::Instant::now();
    let timeout_reply = server.request(
        "GET",
        "/proxy2",
        &[
            ("risu-auth", server.token.as_str()),
            ("risu-url", slow_url.as_str()),
            ("risu-timeout-ms", "200"),
        ],
        b"",
    );
    let elapsed = started.elapsed();
    assert_eq!(timeout_reply.status, 504, "short risu-timeout-ms must trigger 504: {:?}", text(&timeout_reply));
    assert!(elapsed < Duration::from_secs(2), "risu-timeout-ms must not clamp up to 10 minutes (took {elapsed:?})");

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn proxy2_303_preserves_head_and_204_strips_content_encoding() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let saw_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let t_methods = Arc::clone(&saw_methods);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let Some((req_line, _, _)) = read_request(&mut s) else { continue };
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("/");
                    t_methods.lock().unwrap().push(format!("{method} {path}"));
                    if path == "/303" {
                        let head = "HTTP/1.1 303 See Other\r\nLocation: /target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(head.as_bytes());
                    } else if path == "/target" {
                        let head = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(head.as_bytes());
                    } else if path == "/no-content-ce" {
                        let head = "HTTP/1.1 204 No Content\r\nContent-Encoding: gzip\r\nContent-Length: 10\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(head.as_bytes());
                    }
                    let _ = s.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let server = PocketRisu::start("proxy-303-head-204-ce", None, Some(addr.port()));

    let url_303 = pct_encode(&format!("http://{addr}/303"));
    let head_reply = server.request(
        "HEAD",
        "/proxy2",
        &[("risu-auth", server.token.as_str()), ("risu-url", url_303.as_str())],
        b"",
    );
    assert_eq!(head_reply.status, 200);
    let recorded = saw_methods.lock().unwrap().clone();
    assert_eq!(recorded, vec!["HEAD /303".to_string(), "HEAD /target".to_string()], "303 must preserve HEAD: {recorded:?}");

    let url_204 = pct_encode(&format!("http://{addr}/no-content-ce"));
    let reply_204 = server.request(
        "GET",
        "/proxy2",
        &[("risu-auth", server.token.as_str()), ("risu-url", url_204.as_str())],
        b"",
    );
    assert_eq!(reply_204.status, 204);
    assert!(
        !reply_204.headers.iter().any(|(k, _)| k == "content-encoding" || k == "content-length"),
        "204 must strip content-encoding and content-length: {:?}",
        reply_204.headers
    );

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn proxy2_mid_stream_timeout_honors_short_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mid-stream mock");
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    if read_request(&mut s).is_none() {
                        continue;
                    }
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n";
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.flush();
                    for _ in 0..80 {
                        if t_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    let _ = s.write_all(b"4\r\ntail\r\n0\r\n\r\n");
                    let _ = s.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let server = PocketRisu::start("proxy2-midstream-timeout", None, Some(addr.port()));
    let encoded_url = pct_encode(&format!("http://{addr}/stream"));

    let mut client = TcpStream::connect_timeout(&server.addr, Duration::from_secs(5)).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!(
        "GET /proxy2 HTTP/1.1\r\nHost: {}\r\nrisu-auth: {}\r\nrisu-url: {}\r\nrisu-timeout-ms: 250\r\nConnection: close\r\n\r\n",
        server.addr, server.token, encoded_url
    );
    let started = std::time::Instant::now();
    client.write_all(req.as_bytes()).unwrap();
    client.flush().unwrap();

    let mut raw = Vec::new();
    let _ = client.read_to_end(&mut raw);
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "mid-stream deadline should fire promptly near 250ms, took {elapsed:?}"
    );
    let dump = String::from_utf8_lossy(&raw);
    assert!(dump.starts_with("HTTP/1.1 200"), "expected 200 head before mid-stream abort: {dump:?}");
    assert!(dump.contains("hello"), "expected initial chunk before timeout: {dump:?}");
    assert!(!dump.contains("tail"), "trailing chunk after deadline must not arrive: {dump:?}");
    assert!(!dump.ends_with("0\r\n\r\n"), "timed-out chunked stream must abort rather than send clean terminator: {dump:?}");

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn proxy_stream_jobs_reject_url_credentials_and_invalid_base64() {
    let provider = MockServer::start(Mock::Echo);
    let server = PocketRisu::start("jobs-creds-b64", None, Some(provider.port()));

    for bad_url in [
        format!("http://user:pass@127.0.0.1:{}/echo", provider.port()),
        format!("http://user@127.0.0.1:{}/echo", provider.port()),
    ] {
        let reply = server.post_json(
            "/proxy-stream-jobs",
            &format!(r#"{{"url":"{bad_url}","method":"GET"}}"#),
        );
        assert_eq!(reply.status, 400, "embedded credentials must return 400 for {bad_url}: {:?}", text(&reply));
    }

    for bad_body in [
        format!(r#"{{"url":"{}","method":"POST","bodyBase64":"not-valid-base64!!!"}}"#, provider.url("/echo")),
        format!(r#"{{"url":"{}","method":"POST","bodyBase64":123}}"#, provider.url("/echo")),
    ] {
        let reply = server.post_json("/proxy-stream-jobs", &bad_body);
        assert_eq!(reply.status, 400, "invalid bodyBase64 must return 400 for {bad_body}: {:?}", text(&reply));
    }

    assert_eq!(provider.hits(), 0, "invalid proxy-stream-job inputs must not hit upstream");
}
