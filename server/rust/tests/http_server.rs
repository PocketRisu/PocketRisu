use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use pocketrisu_server::{Config, DEFAULT_PORT};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path =
            std::env::temp_dir().join(format!("pocketrisu-rust-http-test-{label}-{pid}-{id}"));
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

struct RunningServer {
    child: Child,
    addr: SocketAddr,
    _stdout_thread: thread::JoinHandle<()>,
    _stderr_thread: thread::JoinHandle<()>,
}

/// Ambient vars that would otherwise flip the loopback default, the update-check
/// path or tunnel availability depending on the developer's shell.
const MANAGED_ENV: &[&str] = &[
    "HOST",
    "PORT",
    "POCKETRISU_ALLOW_NON_LOOPBACK",
    "POCKETRISU_APP_DIR",
    "POCKETRISU_DEPLOYMENT_TYPE",
    "RISU_PUBLIC_STATS_CHECK",
    "RISU_TUNNEL_DISABLED",
    "RISU_UPDATE_CHECK",
    "RISU_UPDATE_URL",
];

impl RunningServer {
    fn spawn(args: &[&str], current_dir: Option<&Path>) -> Self {
        Self::spawn_with(args, current_dir, &[])
    }

    fn spawn_with(args: &[&str], current_dir: Option<&Path>, envs: &[(&str, &str)]) -> Self {
        let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
        let mut cmd = Command::new(bin);
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        for var in MANAGED_ENV {
            cmd.env_remove(var);
        }
        for (key, value) in envs {
            cmd.env(key, value);
        }
        if let Some(dir) = current_dir {
            cmd.current_dir(dir);
        }

        let mut child = cmd.spawn().expect("spawn pocketrisu-server");
        let stdout = child.stdout.take().expect("capture stdout");
        let stderr = child.stderr.take().expect("capture stderr");

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf_clone = Arc::clone(&stderr_buf);
        let stderr_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = stderr_buf_clone.lock() {
                    guard.push_str(&line);
                }
                line.clear();
            }
        });

        let (tx, rx) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut first_line = String::new();
            let res = reader.read_line(&mut first_line).map(|n| (n, first_line));
            let _ = tx.send(res);
            let mut sink = String::new();
            while let Ok(n) = reader.read_line(&mut sink) {
                if n == 0 {
                    break;
                }
                sink.clear();
            }
        });

        let (read_bytes, line) = rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|e| {
                let err_out = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for server startup ({e}); stderr: {err_out:?}")
            })
            .expect("read startup line");
        if read_bytes == 0 {
            let err_out = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
            panic!(
                "server exited before reporting listen address (status: {:?}, stderr: {err_out:?})",
                child.try_wait()
            );
        }

        let prefix = "listening on ";
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix(prefix)
            .unwrap_or_else(|| panic!("unexpected startup line: {trimmed:?}"));
        let (scheme, addr_str) = rest
            .split_once("://")
            .unwrap_or_else(|| panic!("unexpected startup line: {trimmed:?}"));
        assert!(scheme == "http" || scheme == "https", "unexpected scheme: {scheme:?}");
        let addr: SocketAddr = addr_str
            .parse()
            .unwrap_or_else(|e| panic!("invalid listen addr {addr_str:?}: {e}"));
        let opted_out = args.contains(&"--allow-non-loopback")
            || envs
                .iter()
                .any(|(k, _)| *k == "HOST" || *k == "POCKETRISU_ALLOW_NON_LOOPBACK");
        assert!(
            addr.ip().is_loopback() || opted_out,
            "server must bind loopback unless non-loopback is opted in, got {addr}"
        );

        Self {
            child,
            addr,
            _stdout_thread: stdout_thread,
            _stderr_thread: stderr_thread,
        }
    }

    fn connect_addr(&self) -> SocketAddr {
        match self.addr {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), v6.port())
            }
            other => other,
        }
    }

    fn request(&self, method: &str, path: &str) -> HttpResponse {
        self.request_with(method, path, &[])
    }

    fn request_with(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> HttpResponse {
        let mut stream = TcpStream::connect_timeout(&self.connect_addr(), Duration::from_secs(3))
            .expect("connect to loopback server");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .expect("set write timeout");

        let mut extra = String::new();
        if method != "GET" && method != "HEAD" {
            extra.push_str("Content-Length: 0\r\n");
        }
        for (name, value) in headers {
            extra.push_str(&format!("{name}: {value}\r\n"));
        }
        let raw_req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n{extra}Connection: close\r\n\r\n",
            self.addr
        );
        stream
            .write_all(raw_req.as_bytes())
            .expect("write HTTP request");

        let mut raw_resp = Vec::new();
        stream
            .read_to_end(&mut raw_resp)
            .expect("read HTTP response");
        HttpResponse::parse(&raw_resp)
    }

    /// Raw bytes returned for a plaintext request; a TLS-only listener answers
    /// with nothing because the handshake fails.
    fn plaintext_probe(&self, method: &str, path: &str) -> Vec<u8> {
        let mut stream = TcpStream::connect_timeout(&self.connect_addr(), Duration::from_secs(3))
            .expect("connect to server");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("set read timeout");
        let raw_req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.addr
        );
        stream
            .write_all(raw_req.as_bytes())
            .expect("write plaintext request");
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw);
        raw
    }
}

/// HTTPS GET through rustls, trusting only the committed test certificate.
#[allow(deprecated)] // ring provider: deprecated only for post-quantum support
fn tls_request(addr: SocketAddr, ca_pem: &[u8], method: &str, path: &str) -> HttpResponse {
    use rustls::pki_types::pem::PemObject as _;
    use rustls::pki_types::{CertificateDer, ServerName};

    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(ca_pem) {
        roots.add(cert.expect("parse fixture cert")).expect("trust fixture cert");
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("tls protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth();

    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let mut conn = rustls::ClientConnection::new(
        Arc::new(config),
        ServerName::try_from("localhost").expect("server name"),
    )
    .expect("tls connection");
    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);
    let extra = if method == "GET" || method == "HEAD" { "" } else { "Content-Length: 0\r\n" };
    let raw_req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{extra}Connection: close\r\n\r\n");
    tls.write_all(raw_req.as_bytes()).expect("write HTTPS request");
    let mut raw_resp = Vec::new();
    tls.read_to_end(&mut raw_resp).expect("read HTTPS response");
    HttpResponse::parse(&raw_resp)
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HttpResponse {
    status: u16,
    content_type: String,
    body: String,
}

impl HttpResponse {
    fn parse(raw: &[u8]) -> Self {
        let text = String::from_utf8_lossy(raw);
        let (head, body) = text
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("malformed HTTP response: {text:?}"));
        let mut lines = head.lines();
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status code");

        let mut content_type = String::new();
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("content-type") {
                content_type = value.trim().to_ascii_lowercase();
            }
        }

        Self {
            status,
            content_type,
            body: body.to_string(),
        }
    }

    fn assert_not_html(&self) {
        assert!(
            !self.content_type.contains("text/html"),
            "unexpected HTML content-type: {:?}, body: {:?}",
            self.content_type,
            self.body
        );
        let lower = self.body.to_ascii_lowercase();
        assert!(
            !lower.contains("<html") && !lower.contains("<!doctype html"),
            "unexpected HTML body: {:?}",
            self.body
        );
    }
}

#[test]
fn default_config_binds_ipv4_loopback_16177() {
    let config = Config::parse_args::<_, &str>([])
        .expect("default args parse")
        .expect("not help");
    assert_eq!(config.port, DEFAULT_PORT);
    assert_eq!(config.port, 16177);
    assert_eq!(config.dist, None);
    assert_eq!(
        config.bind_addr(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 16177)
    );
}

#[test]
fn rejects_broad_bind_host_flags() {
    assert!(Config::parse_args(["--host", "0.0.0.0"]).is_err());
    assert!(Config::parse_args(["--bind", "0.0.0.0:16177"]).is_err());

    let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
    let output = Command::new(bin)
        .args(["--host", "0.0.0.0"])
        .output()
        .expect("run binary with rejected host flag");
    assert!(!output.status.success(), "--host must be rejected");
}

#[test]
fn rejects_nonexistent_dist_directory() {
    let temp = TempDir::new("missing-dist");
    let missing = temp.path().join("does-not-exist");
    let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
    let output = Command::new(bin)
        .args(["--port", "0", "--dist", missing.to_str().unwrap()])
        .output()
        .expect("run binary with missing dist");
    assert!(!output.status.success(), "missing --dist must fail fast");
}

#[test]
fn healthz_and_missing_routes_without_explicit_dist() {
    let cwd = TempDir::new("no-implicit-dist");
    let implicit_dist = cwd.path().join("dist");
    fs::create_dir_all(&implicit_dist).expect("create implicit dist");
    fs::write(
        implicit_dist.join("index.html"),
        "<!doctype html><html><body>implicit-dist-must-not-be-served</body></html>",
    )
    .expect("write implicit index");

    let server = RunningServer::spawn(&["--port", "0"], Some(cwd.path()));

    let health = server.request("GET", "/healthz");
    assert_eq!(health.status, 200);
    assert!(health.content_type.contains("application/json"));
    assert_eq!(health.body.trim(), r#"{"status":"ok"}"#);

    let health_head = server.request("HEAD", "/healthz");
    assert_eq!(health_head.status, 200);
    assert!(health_head.body.is_empty());

    let health_post = server.request("POST", "/healthz");
    assert_eq!(health_post.status, 405);
    health_post.assert_not_html();

    let root = server.request("GET", "/");
    assert_eq!(root.status, 404);
    root.assert_not_html();

    let asset = server.request("GET", "/assets/app.js");
    assert_eq!(asset.status, 404);
    asset.assert_not_html();

    let api_root = server.request("GET", "/api");
    assert_eq!(api_root.status, 404);
    api_root.assert_not_html();

    let api_slash = server.request("GET", "/api/");
    assert_eq!(api_slash.status, 404);
    api_slash.assert_not_html();

    let api_unported = server.request("GET", "/api/unported");
    assert_eq!(api_unported.status, 404);
    api_unported.assert_not_html();

    let api_get = server.request("GET", "/api/read");
    assert_eq!(api_get.status, 400);
    api_get.assert_not_html();

    let api_post = server.request("POST", "/api/write");
    assert_eq!(api_post.status, 400);
    api_post.assert_not_html();
}

#[test]
fn serves_explicit_dist_with_node_injection_and_fails_honestly() {
    let fixture_root = TempDir::new("explicit-dist");
    let dist = fixture_root.path().join("dist");
    let assets = dist.join("assets");
    let fake_api = dist.join("api");
    fs::create_dir_all(&assets).expect("create assets dir");
    fs::create_dir_all(&fake_api).expect("create fake api dir");

    let index_html =
        "<!doctype html><html><head><title>Synthetic</title></head><body>hello</body></html>";
    fs::write(dist.join("index.html"), index_html).expect("write index.html");
    fs::write(dist.join("healthz"), "dist-healthz-must-not-shadow").expect("write dist healthz");
    fs::write(assets.join("app.js"), "console.log('synthetic');").expect("write app.js");
    fs::write(fake_api.join("leak.txt"), "must-not-leak").expect("write api file");
    fs::write(fixture_root.path().join("secret.txt"), "outside-dist").expect("write secret");

    let save = fixture_root.path().join("save");
    let server = RunningServer::spawn(&["--port", "0", "--dist", dist.to_str().unwrap(), "--save", save.to_str().unwrap()], None);

    let health = server.request("GET", "/healthz");
    assert_eq!(health.status, 200);
    assert_eq!(health.body.trim(), r#"{"status":"ok"}"#);
    assert!(!health.body.contains(dist.to_str().unwrap()));

    let root = server.request("GET", "/");
    assert_eq!(root.status, 200);
    assert!(root.content_type.contains("text/html"));
    assert!(root.body.contains("globalThis.__NODE__ = true"));
    assert!(root.body.contains("globalThis.__PATCH_SYNC__ = true"));
    assert!(root.body.contains("<title>Synthetic</title>"));

    let js = server.request("GET", "/assets/app.js");
    assert_eq!(js.status, 200);
    assert!(js.content_type.contains("javascript"), "expected JS mime, got {:?}", js.content_type);
    assert_eq!(js.body, "console.log('synthetic');");

    for reserved_alias in [
        "/API/leak.txt",
        "/%61pi/leak.txt",
        "//api/leak.txt",
        "/./api/leak.txt",
        "/api%2Fleak.txt",
        "/HEALTHZ",
        "/%68ealthz",
        "/healthz/",
        "/assets//app.js",
    ] {
        let resp = server.request("GET", reserved_alias);
        assert_eq!(resp.status, 404, "expected 404 for {reserved_alias}");
        assert!(!resp.body.contains("must-not-leak"));
        assert!(!resp.body.contains("dist-healthz-must-not-shadow"));
        resp.assert_not_html();
    }

    let missing_asset = server.request("GET", "/assets/missing.js");
    assert_eq!(missing_asset.status, 404);
    missing_asset.assert_not_html();

    let missing_route = server.request("GET", "/some-unported-page");
    assert_eq!(missing_route.status, 404);
    missing_route.assert_not_html();

    let api_get = server.request("GET", "/api/read");
    assert_eq!(api_get.status, 400);
    api_get.assert_not_html();

    let api_post = server.request("POST", "/api/write");
    assert_eq!(api_post.status, 400);
    api_post.assert_not_html();

    let api_static_shadow = server.request("GET", "/api/leak.txt");
    assert_eq!(api_static_shadow.status, 404);
    api_static_shadow.assert_not_html();

    let post_root = server.request("POST", "/");
    assert_eq!(post_root.status, 405);
    post_root.assert_not_html();

    let delete_asset = server.request("DELETE", "/assets/app.js");
    assert_eq!(delete_asset.status, 405);
    delete_asset.assert_not_html();

    let traversal = server.request("GET", "/../secret.txt");
    assert!(
        traversal.status == 400 || traversal.status == 404,
        "path traversal must fail with 400 or 404, got {}",
        traversal.status
    );
    assert!(!traversal.body.contains("outside-dist"));
    traversal.assert_not_html();
}

// ── Non-loopback opt-in, optional TLS, update/tunnel hardening ──────────────

fn tls_fixtures() -> (PathBuf, PathBuf) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
    (dir.join("server.crt"), dir.join("server.key"))
}

fn jwt_for(save_dir: &Path) -> String {
    let db = pocketrisu_server::db::open_db(save_dir).expect("open test db");
    db.kv_set("jwtSecret", b"test-jwt-secret").expect("seed jwt secret");
    drop(db);
    pocketrisu_server::auth::create_server_jwt("test-jwt-secret")
}

/// Minimal one-shot HTTP responder used as the update-check upstream.
fn spawn_update_upstream(body: &'static str) -> u16 {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind update upstream");
    let port = listener.local_addr().expect("upstream port").port();
    thread::spawn(move || {
        for stream in listener.incoming().take(4) {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0u8; 512];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    port
}

#[cfg(unix)]
fn wait_for_file(path: &Path, needle: &str, secs: u64) -> bool {
    for _ in 0..secs * 10 {
        if fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn non_loopback_bind_requires_opt_in() {
    let cfg = Config::parse_args(["--host", "0.0.0.0", "--allow-non-loopback"])
        .expect("--allow-non-loopback accepts --host")
        .expect("not help");
    assert_eq!(cfg.bind_addr().ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));

    let cfg = Config::parse_args(["--bind", "0.0.0.0:16177", "--allow-non-loopback"])
        .expect("--allow-non-loopback accepts --bind")
        .expect("not help");
    assert_eq!(
        cfg.bind_addr(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 16177)
    );

    // The opt-in is order-independent, and loopback stays allowed without it.
    let cfg = Config::parse_args(["--allow-non-loopback", "--host", "10.0.0.5"])
        .expect("flag before --host works")
        .expect("not help");
    assert_eq!(cfg.bind_addr().ip(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)));
    let cfg = Config::parse_args(["--host", "127.0.0.2"])
        .expect("loopback needs no opt-in")
        .expect("not help");
    assert_eq!(cfg.bind_addr().ip(), IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)));
}

#[test]
fn tls_flags_require_both_paths() {
    assert!(Config::parse_args(["--tls-cert", "server.crt"]).is_err());
    assert!(Config::parse_args(["--tls-key", "server.key"]).is_err());
}

#[test]
fn allow_non_loopback_env_binds_wildcard() {
    let save = TempDir::new("non-loopback");
    let server = RunningServer::spawn_with(
        &["--port", "0", "--host", "0.0.0.0", "--save", save.path().to_str().unwrap()],
        None,
        &[("POCKETRISU_ALLOW_NON_LOOPBACK", "1")],
    );
    assert_eq!(server.addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    assert_eq!(server.request("GET", "/healthz").status, 200);
}

#[test]
fn host_env_honoured_only_when_loopback_or_opted_in() {
    let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
    let denied_save = TempDir::new("host-denied");
    let output = Command::new(bin)
        .args(["--port", "0", "--save", denied_save.path().to_str().unwrap()])
        .env("HOST", "0.0.0.0")
        .output()
        .expect("run binary with HOST=0.0.0.0");
    assert!(!output.status.success(), "HOST=0.0.0.0 must be refused without opt-in");

    let wildcard_save = TempDir::new("host-wildcard");
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", wildcard_save.path().to_str().unwrap()],
        None,
        &[("HOST", "0.0.0.0"), ("POCKETRISU_ALLOW_NON_LOOPBACK", "true")],
    );
    assert_eq!(server.addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    assert_eq!(server.request("GET", "/healthz").status, 200);

    // Shells export HOST as a hostname; unparseable values are ignored, like PORT.
    let local_save = TempDir::new("host-local");
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", local_save.path().to_str().unwrap()],
        None,
        &[("HOST", "pocketrisu.local")],
    );
    assert_eq!(server.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
}

#[test]
fn serves_https_with_explicit_tls_cert_and_key() {
    let (crt, key) = tls_fixtures();
    assert!(crt.exists() && key.exists(), "committed TLS fixtures must exist");
    let save = TempDir::new("https-tls");
    let server = RunningServer::spawn_with(
        &[
            "--port", "0",
            "--save", save.path().to_str().unwrap(),
            "--tls-cert", crt.to_str().unwrap(),
            "--tls-key", key.to_str().unwrap(),
            "--allow-non-loopback",
        ],
        None,
        &[],
    );

    let ca = fs::read(&crt).expect("read fixture certificate");
    let health = tls_request(server.connect_addr(), &ca, "GET", "/healthz");
    assert_eq!(health.status, 200);
    assert_eq!(health.body.trim(), r#"{"status":"ok"}"#);

    let plain = server.plaintext_probe("GET", "/healthz");
    assert!(
        !plain.starts_with(b"HTTP/"),
        "plaintext request must not be served on the HTTPS port, got {plain:?}"
    );
}

#[test]
fn no_tls_flag_keeps_plain_http_with_certificates_present() {
    let (crt, key) = tls_fixtures();
    let save = TempDir::new("no-tls");
    let server = RunningServer::spawn(
        &[
            "--port", "0",
            "--save", save.path().to_str().unwrap(),
            "--tls-cert", crt.to_str().unwrap(),
            "--tls-key", key.to_str().unwrap(),
            "--no-tls",
        ],
        None,
    );
    let health = server.request("GET", "/healthz");
    assert_eq!(health.status, 200);
    assert_eq!(health.body.trim(), r#"{"status":"ok"}"#);
}

#[test]
fn update_check_always_reports_self_update_unsupported() {
    // .invalid never resolves, so the online-check failure fallback is exercised.
    let save1 = TempDir::new("update-unsupported-1");
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save1.path().to_str().unwrap()],
        None,
        &[("RISU_UPDATE_URL", "http://pocketrisu-update.invalid/check")],
    );
    let resp = server.request("GET", "/api/update-check");
    assert_eq!(resp.status, 200);
    assert!(
        resp.body.contains("\"canSelfUpdate\":false"),
        "update-check must refuse self-update, got {}",
        resp.body
    );

    let save2 = TempDir::new("update-unsupported-2");
    let disabled = RunningServer::spawn_with(
        &["--port", "0", "--save", save2.path().to_str().unwrap()],
        None,
        &[("RISU_UPDATE_CHECK", "false")],
    );
    let resp = disabled.request("GET", "/api/update-check");
    assert_eq!(resp.status, 200);
    assert!(
        resp.body.contains("\"canSelfUpdate\":false"),
        "disabled update-check must refuse self-update, got {}",
        resp.body
    );
}

#[test]
fn update_check_refuses_self_update_when_online_check_succeeds() {
    let upstream = r#"{"currentVersion":"1.0.0","latestVersion":"9.9.9","hasUpdate":true,"severity":"minor","canSelfUpdate":true}"#;
    let port = spawn_update_upstream(upstream);
    let url = format!("http://127.0.0.1:{port}/check");
    let save = TempDir::new("update-refuse-online");
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.path().to_str().unwrap()],
        None,
        &[("RISU_UPDATE_URL", url.as_str())],
    );

    let resp = server.request("GET", "/api/update-check");
    assert_eq!(resp.status, 200);
    assert!(
        resp.body.contains("\"hasUpdate\":true"),
        "upstream update must be reported, got {}",
        resp.body
    );
    assert!(
        resp.body.contains("\"canSelfUpdate\":false"),
        "a successful check must still refuse self-update, got {}",
        resp.body
    );
}

#[test]
fn refuses_unverified_self_update_and_cloudflared_download() {
    let temp = TempDir::new("hardening");
    let save = temp.path().join("save");
    let jwt = jwt_for(&save);
    // PATH="" keeps the cloudflared lookup empty, as in securityHardening.test.ts.
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.to_str().unwrap()],
        None,
        &[("PATH", "")],
    );

    let update = server.request_with("POST", "/api/self-update", &[("risu-auth", jwt.as_str())]);
    assert_eq!(update.status, 503);
    assert!(
        update.body.contains(
            "Automatic updates are unavailable until release authenticity verification is supported"
        ),
        "self-update body: {}",
        update.body
    );

    let tunnel = server.request_with("POST", "/api/tunnel/start", &[("risu-auth", jwt.as_str())]);
    assert_eq!(tunnel.status, 503);
    assert!(
        tunnel.body.contains("Install cloudflared manually before starting a tunnel"),
        "tunnel start body: {}",
        tunnel.body
    );

    let stop = server.request_with("POST", "/api/tunnel/stop", &[("risu-auth", jwt.as_str())]);
    assert_eq!(stop.status, 200);
    assert!(stop.body.contains("\"status\":\"off\""), "tunnel stop body: {}", stop.body);

    // Auth still runs before the refusals.
    assert_eq!(server.request("POST", "/api/self-update").status, 400);
    assert_eq!(server.request("POST", "/api/tunnel/start").status, 400);
}

/// `kill -0`: true while the pid exists (including the pre-reap zombie window).
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
#[cfg(unix)]
fn tunnel_stop_kills_cloudflared_child() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("tunnel-child");
    let save = temp.path().join("save");
    let bin_dir = save.join("bin");
    fs::create_dir_all(&bin_dir).expect("create save/bin");
    let log = temp.path().join("cloudflared.log");
    let script = bin_dir.join("cloudflared");
    // /api/tunnel/stop kills with SIGKILL, so the pid is observed from here.
    fs::write(
        &script,
        "#!/bin/sh\necho \"started $$\" >> \"$FAKE_CF_LOG\"\n\
         echo \"https://fake-tunnel.trycloudflare.com\" >&2\n\
         while :; do sleep 0.2; done\n",
    )
    .expect("write fake cloudflared");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod fake cloudflared");

    let jwt = jwt_for(&save);
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.to_str().unwrap()],
        None,
        &[("PATH", ""), ("FAKE_CF_LOG", log.to_str().unwrap())],
    );

    let start = server.request_with("POST", "/api/tunnel/start", &[("risu-auth", jwt.as_str())]);
    assert_eq!(start.status, 200, "tunnel start body: {}", start.body);
    assert!(start.body.contains("\"status\":\"starting\""), "body: {}", start.body);
    assert!(wait_for_file(&log, "started", 5), "fake cloudflared never started");
    let pid: u32 = fs::read_to_string(&log)
        .expect("read cloudflared log")
        .lines()
        .find_map(|line| line.strip_prefix("started ").and_then(|pid| pid.trim().parse().ok()))
        .expect("fake cloudflared pid");
    assert!(process_alive(pid), "fake cloudflared should be running after /api/tunnel/start");

    let stop = server.request_with("POST", "/api/tunnel/stop", &[("risu-auth", jwt.as_str())]);
    assert_eq!(stop.status, 200, "tunnel stop body: {}", stop.body);
    for _ in 0..50 {
        if !process_alive(pid) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(!process_alive(pid), "tunnel/stop did not kill the cloudflared child process");
}

// ── Wave 2b: request-logs / patch timings / server backup / pending-send parity ──

/// Raw response with the bytes intact (the String HttpResponse mangles binary
/// and chunked bodies), plus chunked-transfer decoding.
struct RawResponse {
    status: u16,
    content_type: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResponse {
    fn header(&self, name: &str) -> Option<&str> {
        let target = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k == &target)
            .map(|(_, v)| v.as_str())
    }

    fn parse(raw: &[u8]) -> Self {
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header terminator");
        let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
        let head_orig = String::from_utf8_lossy(&raw[..split]).to_string();
        let mut lines_orig = head_orig.lines();
        let _ = lines_orig.next();
        let mut headers = Vec::new();
        for line in lines_orig {
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        let status: u16 = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .expect("status code");
        let content_type = headers
            .iter()
            .find(|(k, _)| k == "content-type")
            .map(|(_, v)| v.to_ascii_lowercase())
            .unwrap_or_default();
        let raw_body = &raw[split + 4..];
        let body = if head.contains("transfer-encoding: chunked") {
            let mut out = Vec::new();
            let mut rest = raw_body;
            while let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") {
                let Ok(size) = usize::from_str_radix(String::from_utf8_lossy(&rest[..line_end]).trim(), 16) else { break };
                if size == 0 {
                    break;
                }
                let start = line_end + 2;
                out.extend_from_slice(&rest[start..start + size]);
                rest = &rest[(start + size + 2).min(rest.len())..];
            }
            out
        } else {
            raw_body.to_vec()
        };
        Self { status, content_type, headers, body }
    }
}

fn http_exchange(
    addr: &SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawResponse {
    let mut stream = TcpStream::connect_timeout(addr, Duration::from_secs(5)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(20))).expect("read timeout");
    stream.set_write_timeout(Some(Duration::from_secs(10))).expect("write timeout");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    let mut full_request = request.into_bytes();
    full_request.extend_from_slice(body);
    let mut reader = stream.try_clone().expect("clone stream");
    let reader_thread = thread::spawn(move || {
        let mut raw = Vec::new();
        match reader.read_to_end(&mut raw) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => {}
            Err(err) => panic!("read response: {err:?}"),
        }
        raw
    });
    let _ = stream.write_all(&full_request);
    let _ = stream.flush();
    let raw = reader_thread.join().expect("reader thread");
    assert!(!raw.is_empty(), "empty HTTP response before headers");
    RawResponse::parse(&raw)
}

fn http_json(
    addr: &SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> serde_json::Value {
    let resp = http_exchange(addr, method, path, headers, body);
    serde_json::from_slice(&resp.body)
        .unwrap_or_else(|e| panic!("{method} {path} → {} ({}): {:?}", resp.status, e, String::from_utf8_lossy(&resp.body)))
}

/// A one-character database with one chat body — enough to prove that reads,
/// patches and exports survive the lazy-chat reassembly paths.
fn seed_database(save: &Path) {
    let db = pocketrisu_server::db::open_db(save).expect("open seed db");
    let doc = serde_json::json!({
        "characters": [{ "chaId": "ch1", "name": "Seed", "chats": [{ "id": "c1", "name": "Chat", "lastDate": 1, "message": [{ "role": "character", "data": "hello world" }] }] }],
        "botPresets": [],
        "settings": { "model": "gpt" },
    });
    db.kv_set("database/database.bin", &pocketrisu_server::risu_save::encode_risu_save_legacy(&doc))
        .expect("seed database.bin");
    drop(db);
}

#[test]
fn request_logs_routes_answer_with_the_node_shapes() {
    let temp = TempDir::new("request-logs");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).expect("create save");
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let auth = [("risu-auth", jwt.as_str())];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let entries = serde_json::json!([
        { "timestamp": now - 5000, "category": "llm", "source": "main", "model": "alpha", "provider": "openai", "url": "https://api.test/v1/chat", "chatId": "c1", "success": true, "durationMs": 120, "inputTokens": 10, "outputTokens": 5, "requestBody": "hello", "responseBody": "world" },
        { "timestamp": now - 4000, "category": "tts", "model": "vox", "url": "https://tts.test/say", "success": false, "durationMs": 80, "errorMessage": "boom", "requestBody": "x" },
        { "timestamp": now - 3000, "category": "llm", "source": "sub", "model": "beta", "provider": "anthropic", "url": "https://api.test/v2/chat", "chatId": "c2", "success": true, "durationMs": 200, "inputTokens": 7, "outputTokens": 3 },
    ]);
    let posted = http_json(&server.addr, "POST", "/api/request-logs", &auth, serde_json::to_vec(&entries).unwrap().as_slice());
    assert_eq!(posted["written"], 3, "post body: {posted}");

    // stats: the flat keys the storage gauge reads (fixes "NaN GB / NaN GB").
    let stats = http_json(&server.addr, "GET", "/api/request-logs/stats", &auth, b"");
    assert_eq!(stats["success"], true);
    assert_eq!(stats["requestCount"], 3);
    assert!(stats["requestBytes"].as_i64().unwrap() > 0, "stats: {stats}");
    assert_eq!(stats["usageCount"], 2, "only llm rows reach the usage table");
    assert_eq!(stats["maxTotalBytes"], 268435456);
    assert_eq!(stats["maxPluginBytes"], 33554432);

    // usage: total/daily/byModel(+provider)/bySource/dimensions, not byDay.
    let usage = http_json(&server.addr, "GET", "/api/request-logs/usage", &auth, b"");
    assert_eq!(usage["success"], true);
    assert_eq!(usage["total"]["requests"], 2, "tts stays out of the usage table: {usage}");
    assert_eq!(usage["total"]["failed"], 0);
    assert!(usage.get("byDay").is_none(), "usage must answer `daily`: {usage}");
    let days: Vec<&str> = usage["daily"].as_array().expect("daily array").iter().map(|d| d["day"].as_str().expect("day")).collect();
    let mut ascending = days.clone();
    ascending.sort_unstable();
    assert_eq!(days, ascending, "daily must be ordered ASC: {days:?}");
    let by_model = usage["byModel"].as_array().unwrap();
    assert!(!by_model.is_empty());
    for item in by_model {
        assert!(item.get("provider").is_some(), "byModel item missing provider: {item}");
    }
    // ORDER BY (SUM(input)+SUM(output)) DESC: alpha (15) leads beta (10).
    assert_eq!(by_model[0]["model"], "alpha");
    let sources: Vec<&str> = usage["bySource"].as_array().unwrap().iter().map(|s| s["source"].as_str().expect("source")).collect();
    assert!(sources.contains(&"main") && sources.contains(&"sub"), "sources: {sources:?}");
    assert_eq!(usage["dimensions"]["models"], serde_json::json!(["alpha", "beta"]));
    assert_eq!(usage["dimensions"]["categories"], serde_json::json!(["llm"]));

    // URL-form filtering: string params bound over HTTP exactly like Node.
    let filtered = http_json(&server.addr, "GET", &format!("/api/request-logs/usage?success=1&categories=llm&since={}", now - 6000), &auth, b"");
    assert_eq!(filtered["total"]["requests"], 2, "filtered usage: {filtered}");
    assert_eq!(filtered["total"]["failed"], 0);
    let failed_only = http_json(&server.addr, "GET", "/api/request-logs?failed=1", &auth, b"");
    assert_eq!(failed_only["total"], 1);
    let chat_only = http_json(&server.addr, "GET", "/api/request-logs?chat_id=c1&success=1", &auth, b"");
    assert_eq!(chat_only["content"].as_array().unwrap().len(), 1);

    // DELETE needs auth (rate-limiter path first), wipes bodies, keeps usage;
    // ?usage=1 also clears the statistics.
    let anon = http_exchange(&server.addr, "DELETE", "/api/request-logs", &[], b"");
    assert_eq!(anon.status, 400);
    let deleted = http_json(&server.addr, "DELETE", "/api/request-logs", &auth, b"");
    assert_eq!(deleted["success"], true);
    let after = http_json(&server.addr, "GET", "/api/request-logs/stats", &auth, b"");
    assert_eq!(after["requestCount"], 0);
    assert_eq!(after["usageCount"], 2, "usage must survive a plain clear: {after}");
    let deleted_usage = http_json(&server.addr, "DELETE", "/api/request-logs?usage=1", &auth, b"");
    assert_eq!(deleted_usage["success"], true);
    let final_stats = http_json(&server.addr, "GET", "/api/request-logs/stats", &auth, b"");
    assert_eq!(final_stats["usageCount"], 0);
}

#[test]
fn cold_db_read_leaves_no_tmp_debug_files() {
    let temp = TempDir::new("no-tmp-logs");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).expect("create save");
    seed_database(&save);
    let jwt = jwt_for(&save);
    for stray in ["/tmp/keys.log", "/tmp/readview.log"] {
        let _ = fs::remove_file(stray);
    }
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let resp = http_exchange(
        &server.addr,
        "GET",
        "/api/read",
        &[("risu-auth", jwt.as_str()), ("file-path", pocketrisu_server::httpx::DB_HEX_KEY)],
        b"",
    );
    assert_eq!(resp.status, 200);
    assert!(!resp.body.is_empty(), "cold read must return the database blob");
    let decoded = pocketrisu_server::risu_save::decode_risu_save(&resp.body).expect("decode read view");
    assert_eq!(decoded["characters"][0]["chaId"], "ch1");
    for stray in ["/tmp/keys.log", "/tmp/readview.log"] {
        assert!(!Path::new(stray).exists(), "{stray} must not be written by reads anymore");
    }
}

#[test]
fn patch_route_returns_numeric_timings_and_last_persist() {
    let temp = TempDir::new("patch-timings");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).expect("create save");
    seed_database(&save);
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let db_hex = pocketrisu_server::httpx::DB_HEX_KEY;

    let server_hash = |server: &RunningServer, jwt: &str| -> String {
        let resp = http_exchange(&server.addr, "GET", "/api/read", &[("risu-auth", jwt), ("file-path", db_hex)], b"");
        assert_eq!(resp.status, 200);
        let decoded = pocketrisu_server::risu_save::decode_risu_save(&resp.body).expect("decode db");
        let normalized = pocketrisu_server::hash::normalize_json(&decoded);
        format!("{:x}", pocketrisu_server::hash::calculate_hash(&normalized))
    };

    let patch = |server: &RunningServer, jwt: &str, patch: serde_json::Value, expected_hash: String| -> serde_json::Value {
        let body = serde_json::to_vec(&serde_json::json!({ "patch": patch, "expectedHash": expected_hash })).unwrap();
        http_json(
            &server.addr,
            "POST",
            "/api/patch",
            &[("risu-auth", jwt), ("file-path", db_hex), ("content-type", "application/json")],
            &body,
        )
    };

    // A real patch: every timing stage is a number (saveMetrics.ts contract).
    let hash = server_hash(&server, &jwt);
    let applied = patch(&server, &jwt, serde_json::json!([{ "op": "add", "path": "/timingsProbe", "value": 1 }]), hash);
    assert_eq!(applied["success"], true, "patch body: {applied}");
    let timings = &applied["timings"];
    for key in ["queueMs", "hashMs", "applyMs", "etagMs", "totalMs"] {
        assert!(timings[key].is_number(), "timings.{key} missing from {applied}");
    }

    // Empty patch (no-op success) carries timings too.
    let hash2 = server_hash(&server, &jwt);
    let noop = patch(&server, &jwt, serde_json::json!([]), hash2);
    assert_eq!(noop["success"], true);
    for key in ["queueMs", "hashMs", "etagMs", "totalMs"] {
        assert!(noop["timings"][key].is_number(), "noop timings.{key} missing from {noop}");
    }

    // A flushed persist feeds the next response's lastPersistMs.
    let flushed = http_json(&server.addr, "POST", "/api/db/flush", &[("risu-auth", &jwt)], b"");
    assert_eq!(flushed["success"], true);
    let hash3 = server_hash(&server, &jwt);
    let persisted = patch(&server, &jwt, serde_json::json!([{ "op": "replace", "path": "/timingsProbe", "value": 2 }]), hash3);
    assert_eq!(persisted["success"], true);
    let last_persist = persisted["timings"]["lastPersistMs"].as_i64();
    assert!(last_persist.is_some_and(|ms| ms >= 0), "lastPersistMs missing after flush: {persisted}");
}

#[test]
fn backup_server_save_streams_ndjson_and_writes_a_restorable_backup() {
    let temp = TempDir::new("server-backup");
    let save = temp.path().join("save");
    let backups = temp.path().join("backups");
    fs::create_dir_all(&save).expect("create save");
    fs::create_dir_all(&backups).expect("create backups");
    {
        let db = pocketrisu_server::db::open_db(&save).expect("open db");
        db.kv_set("config/server-backup-path", backups.to_str().unwrap().as_bytes())
            .expect("configure backups dir");
        db.kv_set("assets/seed-asset.bin", b"asset-bytes!").expect("seed asset");
    }
    seed_database(&save);
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));

    let resp = http_exchange(&server.addr, "POST", "/api/backup/server/save", &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(resp.status, 200);
    assert!(resp.content_type.contains("ndjson"), "content-type: {}", resp.content_type);
    let frames: Vec<serde_json::Value> = String::from_utf8_lossy(&resp.body)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("ndjson frame"))
        .collect();
    let progress: Vec<&serde_json::Value> = frames.iter().filter(|frame| frame["type"] == "progress").collect();
    assert!(!progress.is_empty(), "expected progress frames in {frames:?}");
    let last_progress = progress.last().unwrap();
    assert_eq!(last_progress["current"], last_progress["total"]);
    assert!(last_progress["bytes"].as_i64().unwrap() > 0);
    assert!(last_progress["totalBytes"].as_i64().unwrap() > 0);
    let done = frames.iter().find(|frame| frame["type"] == "done").expect("done frame");
    assert_eq!(done["ok"], true, "done frame: {done}");
    assert_eq!(done["dir"], backups.to_str().unwrap());
    let filename = done["filename"].as_str().expect("filename").to_string();
    let size = done["size"].as_u64().expect("size");

    let written = fs::read(backups.join(&filename)).expect("read saved backup");
    assert_eq!(written.len() as u64, size, "done frame size must match the file");
    assert!(!backups.join(format!("{filename}.tmp")).exists(), "tmp file must be renamed away");

    // Decode the framed entries (decodeBackup layout) and prove the database
    // entry is a reassembled save with chat bodies, not a stripped stub view.
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut offset = 0usize;
    while offset + 4 <= written.len() {
        let name_len = u32::from_le_bytes(written[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        let name = String::from_utf8(written[offset..offset + name_len].to_vec()).unwrap();
        offset += name_len;
        let data_len = u32::from_le_bytes(written[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        entries.push((name, written[offset..offset + data_len].to_vec()));
        offset += data_len;
    }
    assert!(entries.iter().any(|(name, _)| name == "seed-asset.bin"), "asset entry missing: {:?}", entries.iter().map(|(n, _)| n).collect::<Vec<_>>());
    let db_entry = entries.iter().find(|(name, _)| name == "database.risudat").expect("database.risudat entry");
    let db = pocketrisu_server::risu_save::decode_risu_save(&db_entry.1).expect("decode database.risudat");
    assert_eq!(db["characters"][0]["chats"][0]["message"][0]["data"], "hello world");
}

#[test]
fn pending_sends_rate_limit_ignores_spoofed_forwarded_headers() {
    let temp = TempDir::new("pending-sends");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).expect("create save");
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    // 31 unauthenticated POSTs, each claiming a different client IP: the
    // bucket is the socket, so the 31st hits the 30/30s cap regardless.
    let mut statuses = Vec::new();
    for i in 0..32 {
        let xff = format!("198.51.100.{i}");
        let resp = http_exchange(
            &server.addr,
            "POST",
            "/api/pending-sends",
            &[("x-forwarded-for", xff.as_str()), ("x-real-ip", "203.0.113.9"), ("content-type", "application/json")],
            b"{}",
        );
        statuses.push(resp.status);
    }
    assert!(statuses[..30].iter().all(|status| *status == 400), "expected auth-rejected 400s first: {statuses:?}");
    assert_eq!(statuses[30], 429, "spoofed x-forwarded-for bought fresh buckets: {statuses:?}");
    assert_eq!(statuses[31], 429);
}

#[test]
fn public_stats_honours_disable_flag_and_update_url_override() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock stats upstream");
    let mock_addr = listener.local_addr().expect("mock stats addr");
    listener.set_nonblocking(true).expect("nonblocking mock");
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_hits = Arc::clone(&hits);
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        let stats_body = r#"{"dau":4,"yesterdayDau":3,"visits":7,"timezone":"UTC"}"#;
        while !t_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(&stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).is_ok() {
                        if let Some(path) = req_line.split_whitespace().nth(1) {
                            if path != "/shutdown" {
                                t_hits.lock().unwrap().push(path.to_string());
                            }
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        stats_body.len(),
                        stats_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    });

    let update_url = format!("http://{mock_addr}/check");
    for (enabled, expected_body, expected_hits) in [
        ("false", serde_json::json!({ "disabled": true }), vec![] as Vec<String>),
        ("true", serde_json::json!({ "dau": 4, "yesterdayDau": 3, "visits": 7, "timezone": "UTC" }), vec!["/api/public-stats".to_string()]),
    ] {
        hits.lock().unwrap().clear();
        let temp = TempDir::new(&format!("public-stats-{enabled}"));
        let save = temp.path().join("save");
        fs::create_dir_all(&save).expect("create save");
        let server = RunningServer::spawn_with(
            &["--port", "0", "--save", save.to_str().unwrap()],
            None,
            &[
                ("RISU_UPDATE_URL", &update_url),
                ("RISU_UPDATE_CHECK", "false"),
                ("RISU_PUBLIC_STATS_CHECK", enabled),
            ],
        );
        let resp = server.request("GET", "/api/public-stats");
        assert_eq!(resp.status, 200);
        let json: serde_json::Value = serde_json::from_str(&resp.body).expect("json response");
        assert_eq!(json, expected_body);
        assert_eq!(*hits.lock().unwrap(), expected_hits);
    }

    stop.store(true, Ordering::SeqCst);
    if let Ok(mut s) = TcpStream::connect(mock_addr) {
        let _ = s.write_all(b"GET /shutdown HTTP/1.1\r\nHost: mock\r\n\r\n");
    }
    let _ = worker.join();
}

#[test]
fn update_check_forwards_worker_params_detects_deployment_and_falls_back_on_http_error() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock update upstream");
    let mock_addr = listener.local_addr().expect("mock update addr");
    listener.set_nonblocking(true).expect("nonblocking mock");
    let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let return_error = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_paths = Arc::clone(&seen_paths);
    let t_err = Arc::clone(&return_error);
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(&stream);
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line);
                    if let Some(path) = req_line.split_whitespace().nth(1) {
                        if path == "/shutdown" {
                            continue;
                        }
                        t_paths.lock().unwrap().push(path.to_string());
                    }
                    let (status_line, body) = if t_err.load(Ordering::SeqCst) {
                        ("HTTP/1.1 500 Internal Server Error", r#"{"error":"upstream failed"}"#)
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"currentVersion":"1.19.0","latestVersion":"2.0.0","hasUpdate":true,"severity":"optional","canSelfUpdate":true}"#,
                        )
                    };
                    let resp = format!(
                        "{status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    });

    let update_url = format!("http://{mock_addr}/check");

    // Case 1: .portable + package.json + encoded/long lang parameter
    let app_dir = TempDir::new("update-portable");
    fs::write(app_dir.path().join("package.json"), r#"{"version":"1.19.0"}"#).unwrap();
    fs::write(app_dir.path().join(".portable"), "").unwrap();
    let save1 = TempDir::new("update-save1");
    let server1 = RunningServer::spawn_with(
        &["--port", "0", "--save", save1.path().to_str().unwrap()],
        Some(app_dir.path()),
        &[("RISU_UPDATE_URL", &update_url)],
    );
    let resp1 = server1.request("GET", "/api/update-check?lang=ko%26evil=1234567890123456");
    assert_eq!(resp1.status, 200);
    let json1: serde_json::Value = serde_json::from_str(&resp1.body).expect("json1");
    assert_eq!(json1["hasUpdate"], true);
    assert_eq!(json1["deploymentType"], "portable");
    assert_eq!(json1["canSelfUpdate"], false);

    let captured1 = seen_paths.lock().unwrap().pop().expect("upstream request 1");
    let full_url = format!("http://127.0.0.1{captured1}");
    let parsed = reqwest::Url::parse(&full_url).expect("parse upstream query");
    let params: std::collections::HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    assert_eq!(params.get("v").map(String::as_str), Some("1.19.0"));
    assert_eq!(params.get("d").map(String::as_str), Some("portable"));
    assert!(params.get("os").is_some_and(|s| s.contains('-')));
    assert!(params.get("id").is_some_and(|s| !s.is_empty()));
    assert_eq!(params.get("l").map(String::as_str), Some("ko&evil=12345678"));
    assert!(!params.contains_key("evil"));

    // Case 2: empty cwd (missing package.json -> 0.0.0) + HTTP 500 error JSON fallback
    return_error.store(true, Ordering::SeqCst);
    let empty_dir = TempDir::new("update-empty");
    let save2 = TempDir::new("update-save2");
    let server2 = RunningServer::spawn_with(
        &["--port", "0", "--save", save2.path().to_str().unwrap()],
        Some(empty_dir.path()),
        &[("RISU_UPDATE_URL", &update_url)],
    );
    let resp2 = server2.request("GET", "/api/update-check");
    assert_eq!(resp2.status, 200);
    let json2: serde_json::Value = serde_json::from_str(&resp2.body).expect("json2");
    assert_eq!(json2["currentVersion"], "0.0.0");
    assert_eq!(json2["hasUpdate"], false);
    assert_eq!(json2["severity"], "none");
    assert_eq!(json2["canSelfUpdate"], false);

    stop.store(true, Ordering::SeqCst);
    if let Ok(mut s) = TcpStream::connect(mock_addr) {
        let _ = s.write_all(b"GET /shutdown HTTP/1.1\r\nHost: mock\r\n\r\n");
    }
    let _ = worker.join();
}

#[test]
fn supporters_route_caches_and_respects_disable_flag() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock supporters upstream");
    let mock_addr = listener.local_addr().expect("mock supporters addr");
    listener.set_nonblocking(true).expect("nonblocking mock");
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_hits = Arc::clone(&hits);
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        let body = r#"{"enabled":true,"updatedAt":null,"tiers":[],"buckets":[],"supporters":[]}"#;
        while !t_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut reader = BufReader::new(&stream);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).is_ok() {
                        if let Some(path) = req_line.split_whitespace().nth(1) {
                            if path != "/shutdown" {
                                t_hits.lock().unwrap().push(path.to_string());
                            }
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    });

    let update_url = format!("http://{mock_addr}/check");
    let save_disabled = TempDir::new("supporters-off");
    let off = RunningServer::spawn_with(
        &["--port", "0", "--save", save_disabled.path().to_str().unwrap()],
        None,
        &[("RISU_UPDATE_URL", &update_url), ("RISU_UPDATE_CHECK", "false")],
    );
    let off_resp = off.request("GET", "/api/supporters");
    assert_eq!(off_resp.status, 200);
    let off_json: serde_json::Value = serde_json::from_str(&off_resp.body).unwrap();
    assert_eq!(off_json["disabled"], true);
    assert!(hits.lock().unwrap().is_empty());

    let save_on = TempDir::new("supporters-on");
    let on = RunningServer::spawn_with(
        &["--port", "0", "--save", save_on.path().to_str().unwrap()],
        None,
        &[("RISU_UPDATE_URL", &update_url)],
    );
    let first = on.request("GET", "/api/supporters");
    let second = on.request("GET", "/api/supporters");
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    let first_json: serde_json::Value = serde_json::from_str(&first.body).unwrap();
    assert_eq!(first_json["enabled"], true);
    assert_eq!(first_json["nameUrl"], format!("http://{mock_addr}/patreon/name"));
    assert_eq!(*hits.lock().unwrap(), vec!["/supporters".to_string()]);

    stop.store(true, Ordering::SeqCst);
    if let Ok(mut s) = TcpStream::connect(mock_addr) {
        let _ = s.write_all(b"GET /shutdown HTTP/1.1\r\nHost: mock\r\n\r\n");
    }
    let _ = worker.join();
}

fn hex_str(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn make_textured_image(width: u32, height: u32) -> image::DynamicImage {
    let mut img = image::RgbImage::new(width, height);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let r = ((x.wrapping_mul(17) ^ y.wrapping_mul(31)) & 0xff) as u8;
        let g = ((x.wrapping_mul(7).wrapping_add(y.wrapping_mul(13))) & 0xff) as u8;
        let b = ((x ^ y).wrapping_mul(19) & 0xff) as u8;
        *px = image::Rgb([r, g, b]);
    }
    image::DynamicImage::ImageRgb8(img)
}

#[test]
fn inlay_compress_uses_lossy_webp_quality_and_handles_jpeg_and_bmp() {
    use base64::Engine as _;

    let temp = TempDir::new("inlay-lossy");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).expect("create save");
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));

    let session = http_exchange(&server.addr, "POST", "/api/session", &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(session.status, 200);
    let cookie = session
        .header("set-cookie")
        .expect("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let mut jpg_bytes = Vec::new();
    {
        let tex = make_textured_image(256, 256).to_rgb8();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg_bytes, 98);
        enc.encode_image(&tex).expect("encode jpeg");
    }
    let mut bmp_bytes = Vec::new();
    make_textured_image(128, 128)
        .write_to(&mut std::io::Cursor::new(&mut bmp_bytes), image::ImageFormat::Bmp)
        .expect("encode bmp");
    let mut portrait_png = Vec::new();
    make_textured_image(200, 800)
        .write_to(&mut std::io::Cursor::new(&mut portrait_png), image::ImageFormat::Png)
        .expect("encode png");

    for (id, ext, mime, raw) in [
        ("jpg1", "jpg", "image/jpeg", jpg_bytes.as_slice()),
        ("bmp1", "bmp", "image/bmp", bmp_bytes.as_slice()),
        ("png1", "png", "image/png", portrait_png.as_slice()),
    ] {
        let data_uri = format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(raw));
        let payload = serde_json::json!({ "data": data_uri, "ext": ext, "type": "image", "name": id });
        let w = http_exchange(
            &server.addr,
            "POST",
            "/api/write",
            &[
                ("risu-auth", jwt.as_str()),
                ("content-type", "application/octet-stream"),
                ("file-path", hex_str(&format!("inlay/{id}")).as_str()),
            ],
            payload.to_string().as_bytes(),
        );
        assert_eq!(w.status, 200, "write inlay {id}");
    }

    let compress = http_exchange(
        &server.addr,
        "POST",
        "/api/inlays/compress",
        &[("risu-auth", jwt.as_str()), ("content-type", "application/json")],
        br#"{"quality":70}"#,
    );
    assert_eq!(compress.status, 200);
    let sse = String::from_utf8_lossy(&compress.body);
    let done = sse
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .find(|v| v["type"] == "done")
        .unwrap_or_else(|| panic!("missing done SSE frame: {sse}"));
    assert_eq!(done["total"], 3);
    assert!(done["compressed"].as_u64().unwrap_or(0) >= 2, "expected JPEG & BMP to compress: {done}");
    assert!(done["totalSaved"].as_i64().unwrap_or(0) > 0, "expected bytes saved: {done}");
    assert!(save.join("inlays").join("bmp1.webp").exists(), "BMP should convert to webp");

    let thumb_png = http_exchange(
        &server.addr,
        "GET",
        &format!("/api/asset/{}", hex_str("inlay_thumb/png1")),
        &[("cookie", cookie.as_str())],
        b"",
    );
    assert_eq!(thumb_png.status, 200);
    assert_eq!(thumb_png.content_type, "image/webp");
    let decoded = image::load_from_memory(&thumb_png.body).expect("decode webp thumb");
    assert!(decoded.width() <= 320 && decoded.height() <= 320, "dims: {}x{}", decoded.width(), decoded.height());
    assert_eq!(decoded.height(), 320, "portrait 200x800 must scale height to 320");
}

#[test]
fn background_gc_reaps_proxy_stream_and_model_jobs() {
    use base64::Engine as _;

    let mock = TcpListener::bind("127.0.0.1:0").expect("bind mock target");
    let mock_addr = mock.local_addr().unwrap();
    mock.set_nonblocking(true).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match mock.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let temp = TempDir::new("bg-gc");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).expect("create save");
    {
        let db = pocketrisu_server::db::open_db(&save).expect("open db");
        let doc = serde_json::json!({
            "localNetworkMode": true,
            "forceReplaceUrl": format!("http://{mock_addr}/chat"),
            "characters": []
        });
        db.kv_set("database/database.bin", &pocketrisu_server::risu_save::encode_risu_save_legacy(&doc)).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.to_str().unwrap()],
        None,
        &[
            ("POCKETRISU_PROXY_STREAM_GC_MS", "100"),
            ("POCKETRISU_PROXY_STREAM_DONE_GRACE_MS", "100"),
            ("POCKETRISU_MODEL_JOB_CLEANUP_MS", "100"),
            ("POCKETRISU_MODEL_JOB_RETENTION_MS", "100"),
        ],
    );
    let auth = [("risu-auth", jwt.as_str()), ("content-type", "application/json")];

    let proxy_job = http_json(
        &server.addr,
        "POST",
        "/proxy-stream-jobs",
        &auth,
        serde_json::json!({
            "url": format!("http://{mock_addr}/chat"),
            "method": "POST",
            "bodyBase64": base64::engine::general_purpose::STANDARD.encode(b"hi")
        })
        .to_string()
        .as_bytes(),
    );
    let p_id = proxy_job["jobId"].as_str().expect("proxy jobId").to_string();

    let model_job = http_json(
        &server.addr,
        "POST",
        "/api/model-jobs",
        &auth,
        serde_json::json!({
            "targetUrl": format!("http://{mock_addr}/chat"),
            "chatId": "gc-chat-1",
            "kind": "aux",
            "body": "hi"
        })
        .to_string()
        .as_bytes(),
    );
    let m_id = model_job["jobId"].as_str().expect("model jobId").to_string();

    // Poll until background GC reaps both completed jobs.
    let mut reaped_proxy = false;
    let mut reaped_model = false;
    let mut last_ws_status = 0u16;
    let mut last_ws_body = String::new();
    thread::sleep(Duration::from_millis(350));
    for _ in 0..40 {
        if !reaped_proxy {
            let ws_check = http_exchange(
                &server.addr,
                "GET",
                &format!("/proxy-stream-jobs/{p_id}/ws?risu-auth={jwt}"),
                &[
                    ("connection", "Upgrade"),
                    ("upgrade", "websocket"),
                    ("sec-websocket-version", "13"),
                    ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
                ],
                b"",
            );
            last_ws_status = ws_check.status;
            last_ws_body = String::from_utf8_lossy(&ws_check.body).into_owned();
            if ws_check.status == 404 {
                reaped_proxy = true;
            }
        }
        if !reaped_model {
            let m_check = http_exchange(
                &server.addr,
                "GET",
                &format!("/api/model-jobs/{m_id}"),
                &[("risu-auth", jwt.as_str())],
                b"",
            );
            if m_check.status == 404 && !save.join("model-jobs").join(format!("{m_id}.journal")).exists() {
                reaped_model = true;
            }
        }
        if reaped_proxy && reaped_model {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        reaped_proxy,
        "gc_proxy_stream_jobs did not reap completed proxy job (last status {last_ws_status}: {last_ws_body})"
    );
    assert!(reaped_model, "model_jobs::cleanup_loop did not reap completed aux model job");

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn static_head_has_empty_body_and_index_is_no_cache_and_304_etag() {
    let temp = TempDir::new("static-head");
    let dist = temp.path().join("dist");
    let assets = dist.join("assets");
    let save = temp.path().join("save");
    fs::create_dir_all(&assets).unwrap();
    fs::create_dir_all(&save).unwrap();
    fs::write(dist.join("index.html"), "<!doctype html><html><head><title>x</title></head><body>ok</body></html>").unwrap();
    let js = b"console.log(123);";
    fs::write(assets.join("app.js"), js).unwrap();

    let server = RunningServer::spawn(
        &["--port", "0", "--dist", dist.to_str().unwrap(), "--save", save.to_str().unwrap()],
        None,
    );

    let idx = http_exchange(&server.addr, "GET", "/", &[], b"");
    assert_eq!(idx.status, 200);
    assert_eq!(idx.header("cache-control"), Some("no-cache"));
    assert!(String::from_utf8_lossy(&idx.body).contains("globalThis.__NODE__ = true"));

    let head = http_exchange(&server.addr, "HEAD", "/assets/app.js", &[], b"");
    assert_eq!(head.status, 200);
    assert_eq!(head.header("content-length"), Some("17"));
    assert!(head.body.is_empty(), "HEAD response must have empty body");
    let etag = head.header("etag").expect("static asset etag").to_string();

    let cached = http_exchange(&server.addr, "GET", "/assets/app.js", &[("if-none-match", etag.as_str())], b"");
    assert_eq!(cached.status, 304);
    assert!(cached.body.is_empty());
}

#[test]
fn migrate_upload_rejects_oversized_body_while_streaming() {
    let temp = TempDir::new("migrate-cap");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.to_str().unwrap()],
        None,
        &[("RISU_BACKUP_IMPORT_MAX_BYTES", "1024")],
    );

    let big = vec![b'Z'; 2048];
    let mut stream = TcpStream::connect_timeout(&server.addr, Duration::from_secs(5)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!(
        "POST /api/migrate/save-folder/upload HTTP/1.1\r\nHost: {}\r\nrisu-auth: {}\r\nContent-Type: application/zip\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
        server.addr,
        jwt,
        big.len()
    );
    let mut reader = stream.try_clone().expect("clone stream");
    let reader_thread = thread::spawn(move || {
        let mut raw = Vec::new();
        match reader.read_to_end(&mut raw) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => {}
            Err(err) => panic!("read response: {err:?}"),
        }
        raw
    });
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&big);
    let _ = stream.write_all(b"\r\n0\r\n\r\n");
    let _ = stream.flush();
    let raw = reader_thread.join().expect("reader thread");
    assert!(!raw.is_empty(), "empty HTTP response before headers");
    let resp = RawResponse::parse(&raw);
    assert_eq!(resp.status, 413, "body: {}", String::from_utf8_lossy(&resp.body));
}

#[test]
#[cfg(unix)]
fn shutdown_kills_running_tunnel_child() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("shutdown-tunnel");
    let save = temp.path().join("save");
    let bin_dir = save.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let log = temp.path().join("cf.log");
    let script = bin_dir.join("cloudflared");
    fs::write(
        &script,
        "#!/bin/sh\necho \"started $$\" >> \"$FAKE_CF_LOG\"\n\
         echo \"https://shutdown-test.trycloudflare.com\" >&2\n\
         while :; do sleep 0.2; done\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let jwt = jwt_for(&save);
    let mut server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.to_str().unwrap()],
        None,
        &[("PATH", ""), ("FAKE_CF_LOG", log.to_str().unwrap())],
    );
    let start = server.request_with("POST", "/api/tunnel/start", &[("risu-auth", jwt.as_str())]);
    assert_eq!(start.status, 200);
    assert!(wait_for_file(&log, "started", 5));
    let cf_pid: u32 = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("started ").and_then(|p| p.trim().parse().ok()))
        .expect("cloudflared pid");
    assert!(process_alive(cf_pid));

    let srv_pid = server.child.id();
    assert!(Command::new("kill").args(["-TERM", &srv_pid.to_string()]).status().unwrap().success());
    let exit_status = server.child.wait().expect("wait server exit");
    assert!(exit_status.success(), "server should exit cleanly on SIGTERM, got {exit_status:?}");

    for _ in 0..50 {
        if !process_alive(cf_pid) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!process_alive(cf_pid), "graceful shutdown left cloudflared child {cf_pid} orphaned");
}

#[test]
fn startup_migrates_legacy_kv_inlays_to_filesystem() {
    use base64::Engine as _;

    let temp = TempDir::new("startup-inlay-migrate");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    let mut png = Vec::new();
    make_textured_image(8, 8)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let data_uri = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&png));
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let row = serde_json::json!({ "type": "image", "ext": "png", "name": "legacy1", "data": data_uri });
        db.kv_set("inlay/legacy1", row.to_string().as_bytes()).unwrap();
    }
    let _server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], None);

    let migrated_file = save.join("inlays").join("legacy1.png");
    assert!(migrated_file.exists(), "legacy1.png should be migrated to filesystem on boot");
    assert_eq!(fs::read(&migrated_file).unwrap(), png);
    assert!(save.join("inlays").join(".migrated_to_fs").exists());
    let db = pocketrisu_server::db::open_db(&save).unwrap();
    assert!(db.kv_get("inlay/legacy1").is_none(), "legacy KV inlay row should be deleted");
}

fn connect_ws(addr: std::net::SocketAddr, path: &str) -> (TcpStream, Vec<u8>) {
    let mut s = TcpStream::connect(addr).expect("connect ws");
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = s.read(&mut tmp).expect("read upgrade response");
        assert!(n > 0, "EOF during WS upgrade");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr = String::from_utf8_lossy(&buf[..pos]);
            assert!(hdr.starts_with("HTTP/1.1 101"), "expected 101, got: {hdr}");
            let rest = buf.split_off(pos + 4);
            return (s, rest);
        }
    }
}

fn read_exact_buffered(s: &mut TcpStream, buf: &mut Vec<u8>, need: usize) {
    let mut tmp = [0u8; 1024];
    while buf.len() < need {
        let n = s.read(&mut tmp).expect("read ws bytes");
        assert!(n > 0, "unexpected EOF waiting for {need} bytes (have {})", buf.len());
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn next_ws_frame(s: &mut TcpStream, buf: &mut Vec<u8>) -> (u8, Vec<u8>) {
    read_exact_buffered(s, buf, 2);
    let b0 = buf[0];
    let b1 = buf[1];
    buf.drain(..2);
    let opcode = b0 & 0x0f;
    let masked = (b1 & 0x80) != 0;
    let mut len = (b1 & 0x7f) as usize;
    if len == 126 {
        read_exact_buffered(s, buf, 2);
        len = u16::from_be_bytes([buf[0], buf[1]]) as usize;
        buf.drain(..2);
    } else if len == 127 {
        read_exact_buffered(s, buf, 8);
        len = u64::from_be_bytes(buf[..8].try_into().unwrap()) as usize;
        buf.drain(..8);
    }
    let mask = if masked {
        read_exact_buffered(s, buf, 4);
        let m = [buf[0], buf[1], buf[2], buf[3]];
        buf.drain(..4);
        Some(m)
    } else {
        None
    };
    read_exact_buffered(s, buf, len);
    let mut payload: Vec<u8> = buf.drain(..len).collect();
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    (opcode, payload)
}

#[test]
fn ws_streams_model_job_bytes_and_performs_clean_close_handshake() {
    let mock = TcpListener::bind("127.0.0.1:0").expect("bind mock target");
    let mock_addr = mock.local_addr().unwrap();
    mock.set_nonblocking(true).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match mock.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let body = b"hello-ws-payload";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.write_all(body);
                    let _ = s.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let temp = TempDir::new("ws-close");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let doc = serde_json::json!({
            "localNetworkMode": true,
            "forceReplaceUrl": format!("http://{mock_addr}/chat"),
            "characters": []
        });
        db.kv_set("database/database.bin", &pocketrisu_server::risu_save::encode_risu_save_legacy(&doc)).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let auth = [("risu-auth", jwt.as_str()), ("content-type", "application/json")];

    // 1. Model-job WS must stream non-empty binary payload and send a Close frame.
    let mj = http_json(
        &server.addr,
        "POST",
        "/api/model-jobs",
        &auth,
        serde_json::json!({
            "targetUrl": format!("http://{mock_addr}/chat"),
            "chatId": "ws-chat-1",
            "kind": "aux",
            "body": "hi"
        })
        .to_string()
        .as_bytes(),
    );
    let m_id = mj["jobId"].as_str().expect("model jobId");
    let (mut m_ws, mut m_buf) = connect_ws(server.addr, &format!("/api/model-jobs/{m_id}/ws?risu-auth={jwt}"));
    let mut saw_headers = false;
    let mut binary_data = Vec::new();
    let mut saw_end = false;
    let mut saw_close = false;
    for _ in 0..32 {
        let (op, payload) = next_ws_frame(&mut m_ws, &mut m_buf);
        match op {
            1 => {
                let s = String::from_utf8_lossy(&payload);
                if s.contains("\"headers\"") {
                    saw_headers = true;
                }
                if s.contains("\"end\"") {
                    saw_end = true;
                }
            }
            2 => binary_data.extend_from_slice(&payload),
            8 => {
                saw_close = true;
                // Complete RFC 6455 close handshake cleanly.
                let _ = m_ws.write_all(&[0x88, 0x80, 0x11, 0x22, 0x33, 0x44]);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_headers, "model-job WS missing headers text frame");
    assert_eq!(binary_data, b"hello-ws-payload", "model-job WS did not stream journal bytes");
    assert!(saw_end, "model-job WS missing end text frame");
    assert!(saw_close, "model-job WS did not send RFC 6455 Close frame");

    // 1b. HTTP GET /api/model-jobs/{m_id}/stream must also stream journal bytes (not 0 bytes).
    let m_stream = http_exchange(
        &server.addr,
        "GET",
        &format!("/api/model-jobs/{m_id}/stream"),
        &[("risu-auth", jwt.as_str())],
        b"",
    );
    assert_eq!(m_stream.status, 200);
    assert_eq!(m_stream.body, b"hello-ws-payload", "model-job HTTP stream must return full journal bytes");

    // 2. Proxy-stream WS must echo Close frame when client sends Close after done.
    let pj = http_json(
        &server.addr,
        "POST",
        "/proxy-stream-jobs",
        &auth,
        serde_json::json!({
            "url": format!("http://{mock_addr}/chat"),
            "method": "POST",
            "bodyBase64": ""
        })
        .to_string()
        .as_bytes(),
    );
    let p_id = pj["jobId"].as_str().expect("proxy jobId");
    let (mut p_ws, mut p_buf) = connect_ws(server.addr, &format!("/proxy-stream-jobs/{p_id}/ws?risu-auth={jwt}"));
    let mut saw_done = false;
    for _ in 0..32 {
        let (op, payload) = next_ws_frame(&mut p_ws, &mut p_buf);
        if op == 1 && String::from_utf8_lossy(&payload).contains("\"done\"") {
            saw_done = true;
            break;
        }
    }
    assert!(saw_done, "proxy-stream WS did not deliver done frame");
    p_ws.write_all(&[0x88, 0x80, 0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
    p_ws.flush().unwrap();
    let mut echoed_close = false;
    for _ in 0..8 {
        let (op, _) = next_ws_frame(&mut p_ws, &mut p_buf);
        if op == 8 {
            echoed_close = true;
            break;
        }
    }
    assert!(echoed_close, "proxy-stream WS did not echo Close frame on client close");

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn inlay_compress_accepts_same_host_session_cookie_without_jwt() {
    use base64::Engine as _;

    let temp = TempDir::new("inlay-cookie-only");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).expect("create save");
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));

    let session = http_exchange(&server.addr, "POST", "/api/session", &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(session.status, 200);
    let cookie = session
        .header("set-cookie")
        .expect("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let mut bmp_bytes = Vec::new();
    make_textured_image(64, 64)
        .write_to(&mut std::io::Cursor::new(&mut bmp_bytes), image::ImageFormat::Bmp)
        .expect("encode bmp");
    let data_uri = format!("data:image/bmp;base64,{}", base64::engine::general_purpose::STANDARD.encode(&bmp_bytes));
    let payload = serde_json::json!({ "data": data_uri, "ext": "bmp", "type": "image", "name": "cookie_bmp" });
    let w = http_exchange(
        &server.addr,
        "POST",
        "/api/write",
        &[
            ("risu-auth", jwt.as_str()),
            ("content-type", "application/octet-stream"),
            ("file-path", hex_str("inlay/cookie_bmp").as_str()),
        ],
        payload.to_string().as_bytes(),
    );
    assert_eq!(w.status, 200);

    let same_origin = format!("http://{}", server.addr);
    let compress = http_exchange(
        &server.addr,
        "POST",
        "/api/inlays/compress",
        &[
            ("cookie", cookie.as_str()),
            ("origin", same_origin.as_str()),
            ("content-type", "application/json"),
        ],
        br#"{"quality":70}"#,
    );
    assert_eq!(compress.status, 200, "cookie + same-host origin must succeed: {}", String::from_utf8_lossy(&compress.body));
    let sse = String::from_utf8_lossy(&compress.body);
    let done = sse
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .find(|v| v["type"] == "done")
        .unwrap_or_else(|| panic!("missing done SSE frame: {sse}"));
    assert_eq!(done["total"], 1);

    let cross_origin = http_exchange(
        &server.addr,
        "POST",
        "/api/inlays/compress",
        &[
            ("cookie", cookie.as_str()),
            ("origin", "http://evil.example"),
            ("content-type", "application/json"),
        ],
        br#"{"quality":70}"#,
    );
    assert_eq!(cross_origin.status, 403, "cross-origin cookie request must be rejected");
}

#[test]
fn model_job_abort_allows_recreate_and_stream_skips_gzip_compression() {
    let mock = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let mock_addr = mock.local_addr().unwrap();
    mock.set_nonblocking(true).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let payload_2k = vec![b'z'; 2048];
    let payload_srv = payload_2k.clone();
    let req_num = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let t_req_num = Arc::clone(&req_num);
    let worker = thread::spawn(move || {
        let mut held_sockets = Vec::new();
        while !t_stop.load(Ordering::SeqCst) {
            match mock.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let idx = t_req_num.fetch_add(1, Ordering::SeqCst);
                    if idx == 0 {
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: slow\n\n");
                        let _ = s.flush();
                        // Hold open until test finishes so DELETE aborts in-flight stream.
                        held_sockets.push(s);
                    } else {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_srv.len()
                        );
                        let _ = s.write_all(head.as_bytes());
                        let _ = s.write_all(&payload_srv);
                        let _ = s.flush();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let temp = TempDir::new("mj-abort-recreate");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let doc = serde_json::json!({
            "localNetworkMode": true,
            "forceReplaceUrl": format!("http://{mock_addr}/v1"),
            "characters": []
        });
        db.kv_set("database/database.bin", &pocketrisu_server::risu_save::encode_risu_save_legacy(&doc)).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let auth = [("risu-auth", jwt.as_str()), ("content-type", "application/json")];

    let job1 = http_json(
        &server.addr,
        "POST",
        "/api/model-jobs",
        &auth,
        serde_json::json!({
            "targetUrl": format!("http://{mock_addr}/v1"),
            "chatId": "abort-chat",
            "characterId": "abort-char",
            "kind": "main",
            "body": "first"
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(job1["wsStream"], true);
    let id1 = job1["jobId"].as_str().unwrap().to_string();
    assert!(save.join("model-jobs.db").exists(), "dedicated model-jobs.db must exist");

    for _ in 0..40 {
        let st = http_json(&server.addr, "GET", &format!("/api/model-jobs/{id1}"), &[("risu-auth", jwt.as_str())], b"");
        if st.get("upstreamStatus").and_then(|v| v.as_u64()) == Some(200) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    let del = http_json(&server.addr, "DELETE", &format!("/api/model-jobs/{id1}"), &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(del["success"], true);
    assert_eq!(del["aborted"], true);

    // Must immediately allow recreating a main job for the same chat & character (no 409 lockout).
    let job2_resp = http_exchange(
        &server.addr,
        "POST",
        "/api/model-jobs",
        &auth,
        serde_json::json!({
            "targetUrl": format!("http://{mock_addr}/v1"),
            "chatId": "abort-chat",
            "characterId": "abort-char",
            "kind": "main",
            "body": "second"
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(job2_resp.status, 200, "recreate after abort failed: {}", String::from_utf8_lossy(&job2_resp.body));
    let job2: serde_json::Value = serde_json::from_slice(&job2_resp.body).unwrap();
    assert_eq!(job2["wsStream"], true);
    let id2 = job2["jobId"].as_str().unwrap().to_string();

    // Verify /stream honours Cache-Control: no-transform and skips gzip even with Accept-Encoding: gzip.
    let m_stream = http_exchange(
        &server.addr,
        "GET",
        &format!("/api/model-jobs/{id2}/stream"),
        &[("risu-auth", jwt.as_str()), ("accept-encoding", "gzip")],
        b"",
    );
    assert_eq!(m_stream.status, 200);
    assert!(m_stream.header("cache-control").unwrap_or("").contains("no-transform"));
    assert!(m_stream.header("content-encoding").is_none(), "model-job stream must not be gzip-compressed");
    assert_eq!(m_stream.body, payload_2k);

    // WS replay handles client Close cleanly.
    let (mut ws, mut ws_buf) = connect_ws(server.addr, &format!("/api/model-jobs/{id2}/ws?risu-auth={jwt}"));
    let mut saw_close = false;
    for _ in 0..32 {
        let (op, _) = next_ws_frame(&mut ws, &mut ws_buf);
        if op == 8 {
            saw_close = true;
            let _ = ws.write_all(&[0x88, 0x80, 0x11, 0x22, 0x33, 0x44]);
            break;
        }
    }
    assert!(saw_close, "model-job WS did not complete close handshake");

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn proxy_stream_job_emits_error_not_done_on_abrupt_upstream_drop() {
    use base64::Engine as _;

    let mock = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let mock_addr = mock.local_addr().unwrap();
    mock.set_nonblocking(true).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match mock.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    // Announce 100 bytes then truncate after 7 bytes to force stream error.
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial");
                    let _ = s.flush();
                    let _ = s.shutdown(std::net::Shutdown::Both);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let temp = TempDir::new("psj-drop");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let doc = serde_json::json!({
            "localNetworkMode": true,
            "forceReplaceUrl": format!("http://{mock_addr}/chat"),
            "characters": []
        });
        db.kv_set("database/database.bin", &pocketrisu_server::risu_save::encode_risu_save_legacy(&doc)).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let auth = [("risu-auth", jwt.as_str()), ("content-type", "application/json")];

    let pj = http_json(
        &server.addr,
        "POST",
        "/proxy-stream-jobs",
        &auth,
        serde_json::json!({
            "url": format!("http://{mock_addr}/chat"),
            "method": "POST",
            "bodyBase64": base64::engine::general_purpose::STANDARD.encode(b"hi")
        })
        .to_string()
        .as_bytes(),
    );
    let p_id = pj["jobId"].as_str().expect("proxy jobId");
    let (mut p_ws, mut p_buf) = connect_ws(server.addr, &format!("/proxy-stream-jobs/{p_id}/ws?risu-auth={jwt}"));
    let mut saw_error = false;
    let mut saw_done = false;
    for _ in 0..32 {
        let (op, payload) = next_ws_frame(&mut p_ws, &mut p_buf);
        if op == 1 {
            let txt = String::from_utf8_lossy(&payload);
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                match v.get("type").and_then(|t| t.as_str()) {
                    Some("error") => {
                        saw_error = true;
                        break;
                    }
                    Some("done") => {
                        saw_done = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(saw_error && !saw_done, "abrupt drop must emit error (never done): saw_error={saw_error}, saw_done={saw_done}");

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn wave3_stats_queries_non_db_patch_bulk_and_streaming_plugin_storage() {
    use pocketrisu_server::hash::calculate_hash;
    use pocketrisu_server::msgpack;
    use pocketrisu_server::risu_save::encode_risu_save_legacy;

    let temp = TempDir::new("wave3-regressions");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let doc = serde_json::json!({
            "username": "wave3",
            "characters": [
                { "chaId": "c-live", "name": "Live", "chats": [], "trashTime": 100 }
            ],
            "nodeOnlyArchivedCharacters": [
                { "chaId": "c-arch-not-trashed", "archivedAt": 50 },
                { "chaId": "c-arch-trashed", "archivedAt": 60, "trashedAt": 70 }
            ],
            "modules": []
        });
        db.kv_set("database/database.bin", &encode_risu_save_legacy(&doc)).unwrap();
        db.kv_set("custom/settings.bin", &msgpack::encode(&serde_json::json!({ "k": 1 }))).unwrap();
        pocketrisu_server::plugin_storage::PluginStorage::set(&db, "p1", &serde_json::json!({ "v": "x".repeat(400) })).unwrap();
    }

    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let auth = [("risu-auth", jwt.as_str()), ("content-type", "application/json")];

    let send_raw = |method: &str, path: &str, hdrs: &[(&str, &str)], body: &[u8]| -> (u16, String, Vec<u8>) {
        let mut s = TcpStream::connect_timeout(&server.addr, Duration::from_secs(3)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let has_cl = hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", server.addr);
        if !has_cl && !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (k, v) in hdrs {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).unwrap();
        if !body.is_empty() {
            s.write_all(body).unwrap();
        }
        s.flush().unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("http header split");
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let status: u16 = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut body_bytes = raw[split + 4..].to_vec();
        if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
            let mut decoded = Vec::new();
            let mut pos = 0usize;
            while pos < body_bytes.len() {
                let Some(crlf) = body_bytes[pos..].windows(2).position(|w| w == b"\r\n") else { break };
                let size_hex = String::from_utf8_lossy(&body_bytes[pos..pos + crlf]);
                let size = usize::from_str_radix(size_hex.split(';').next().unwrap().trim(), 16).unwrap_or(0);
                pos += crlf + 2;
                if size == 0 || pos + size > body_bytes.len() {
                    break;
                }
                decoded.extend_from_slice(&body_bytes[pos..pos + size]);
                pos += size + 2;
            }
            body_bytes = decoded;
        }
        (status, head, body_bytes)
    };

    // 1. Claim session + warm db_cache via /api/read
    let sid = "wave3-sess";
    let claim = http_json(&server.addr, "POST", "/api/session/claim", &[("risu-auth", jwt.as_str()), ("x-session-id", sid)], b"{}");
    assert_eq!(claim["ok"], true, "{claim}");
    let auth_sess = [("risu-auth", jwt.as_str()), ("x-session-id", sid), ("content-type", "application/json")];
    let read_resp = http_exchange(&server.addr, "GET", "/api/read", &[("risu-auth", jwt.as_str()), ("file-path", "64617461626173652f64617461626173652e62696e")], b"");
    assert_eq!(read_resp.status, 200);

    // 2. /api/db/stats exposes prefixes["database/database.bin"] and counts trashedAt (not archivedAt).
    let stats = http_json(&server.addr, "GET", "/api/db/stats", &[("risu-auth", jwt.as_str())], b"");
    assert!(stats["prefixes"]["database/database.bin"]["totalSize"].as_u64().unwrap_or(0) > 0, "{stats}");
    assert_eq!(stats["prefixes"]["database/database.bin"]["count"], 1);
    assert_eq!(stats["trashed"]["available"], true);
    assert_eq!(stats["trashed"]["count"], 2, "1 live trashTime + 1 archived trashedAt: {stats}");

    // 3. /api/logs honours numeric query params (`limit`, `before_id`) and count excludes `before_id`.
    let _ = http_json(
        &server.addr,
        "POST",
        "/api/logs",
        &auth,
        br#"[{"message":"m1"},{"message":"m2"},{"message":"m3"}]"#,
    );
    let page1 = http_json(&server.addr, "GET", "/api/logs?limit=2", &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(page1["content"].as_array().unwrap().len(), 2);
    let total_all = page1["total"].as_i64().unwrap();
    let oldest_id = page1["content"][1]["id"].as_i64().unwrap();
    let page2 = http_json(&server.addr, "GET", &format!("/api/logs?limit=2&before_id={oldest_id}"), &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(page2["total"].as_i64().unwrap(), total_all);
    assert!(page2["content"].as_array().unwrap().iter().all(|r| r["id"].as_i64().unwrap() < oldest_id));

    // 4. Non-DB /api/patch isolates custom key and never overwrites live db_cache.
    let custom_hex: String = "custom/settings.bin".as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let custom_hash = format!("{:x}", calculate_hash(&serde_json::json!({ "k": 1 })));
    let patch_res = http_json(
        &server.addr,
        "POST",
        "/api/patch",
        &[("risu-auth", jwt.as_str()), ("x-session-id", sid), ("file-path", custom_hex.as_str()), ("content-type", "application/json")],
        serde_json::json!({ "expectedHash": custom_hash, "patch": [{ "op": "replace", "path": "/k", "value": 2 }] }).to_string().as_bytes(),
    );
    assert_eq!(patch_res["success"], true, "{patch_res}");
    let custom_read = http_exchange(&server.addr, "GET", "/api/read", &[("risu-auth", jwt.as_str()), ("file-path", custom_hex.as_str())], b"");
    let decoded_custom = msgpack::decode(&custom_read.body).unwrap();
    assert_eq!(decoded_custom["k"], 2);
    let db_stats_after = http_json(&server.addr, "GET", "/api/db/stats", &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(db_stats_after["trashed"]["available"], true, "live db_cache preserved after non-DB patch");

    // 5. /api/assets/bulk-read enforces 2000-key limit and non-array rejection.
    let too_many: Vec<String> = (0..2001).map(|i| format!("assets/{i}.png")).collect();
    let bulk_resp = http_exchange(
        &server.addr,
        "POST",
        "/api/assets/bulk-read",
        &auth_sess,
        serde_json::to_string(&too_many).unwrap().as_bytes(),
    );
    assert_eq!(bulk_resp.status, 413);

    // 6. /api/characters/archive-batch returns non-null stub payload.
    let batch_res = http_json(
        &server.addr,
        "POST",
        "/api/characters/archive-batch",
        &auth_sess,
        br#"{"chaIds":["c-live"]}"#,
    );
    assert_eq!(batch_res["ok"], true, "{batch_res}");
    assert_eq!(batch_res["results"][0]["stub"]["chaId"], "c-live", "{batch_res}");

    // 7. /api/plugin-storage/all streams NDJSON and supports gzip when requested.
    let ps_resp = http_exchange(
        &server.addr,
        "GET",
        "/api/plugin-storage/all",
        &[("risu-auth", jwt.as_str()), ("accept-encoding", "gzip")],
        b"",
    );
    assert_eq!(ps_resp.status, 200);
    assert!(ps_resp.headers.iter().any(|(k, v)| k == "content-encoding" && v.to_ascii_lowercase().contains("gzip")), "expected gzip on /api/plugin-storage/all: {:?}", ps_resp.headers);
    let mut dec = flate2::read::GzDecoder::new(ps_resp.body.as_slice());
    let mut gunzipped = String::new();
    std::io::Read::read_to_string(&mut dec, &mut gunzipped).unwrap();
    assert!(gunzipped.contains("\"p1\""));

    // 8. Malformed Content-Length returns 400 fail-closed.
    let (bad_cl_status, _, _) = send_raw(
        "POST",
        "/api/logs",
        &[("risu-auth", jwt.as_str()), ("content-length", "abc")],
        b"[]",
    );
    assert_eq!(bad_cl_status, 400);
}

#[test]
fn wave1_hardening_logs_backup_path_zip_bomb_and_chat_delta() {
    use std::io::Write as _;
    use pocketrisu_server::hash::calculate_hash;
    use pocketrisu_server::risu_save::encode_risu_save_legacy;

    let temp = TempDir::new("wave1-hardening");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let doc = serde_json::json!({
            "formatversion": 2,
            "characters": [{
                "chaId": "c1",
                "name": "Alice",
                "chats": [{ "id": "chat-1", "name": "c1", "message": [{ "role": "user", "data": "hello" }] }],
                "chatPage": 0
            }]
        });
        db.kv_set("database/database.bin", &encode_risu_save_legacy(&doc)).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.to_str().unwrap()],
        Some(temp.path()),
        &[("RISU_BACKUP_IMPORT_MAX_BYTES", "65536")],
    );

    let sess = http_json(
        &server.addr,
        "POST",
        "/api/session",
        &[("risu-auth", jwt.as_str()), ("x-session-id", "w1-sess")],
        b"{}",
    );
    assert_eq!(sess["ok"], true);
    let auth_sess = [("risu-auth", jwt.as_str()), ("x-session-id", "w1-sess"), ("content-type", "application/json")];

    // 1. POST /api/logs forces origin = "client" and ignores non-object/non-string-message rows.
    let log_res = http_json(
        &server.addr,
        "POST",
        "/api/logs",
        &auth_sess,
        br#"[{"origin":"server","message":"spoofed"},{"message":123},null]"#,
    );
    assert_eq!(log_res["written"], 1, "{log_res}");
    let logs_list = http_json(&server.addr, "GET", "/api/logs?origin=client", &[("risu-auth", jwt.as_str())], b"");
    let log_rows = logs_list["content"].as_array().expect("logs content array");
    assert_eq!(log_rows.len(), 1);
    assert_eq!(log_rows[0]["origin"], "client");
    assert_eq!(log_rows[0]["message"], "spoofed");
    let server_logs = http_json(&server.addr, "GET", "/api/logs?origin=server", &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(server_logs["content"].as_array().unwrap().len(), 0);

    // 2. PUT /api/backup/server/path rejects lexical "safe/../save" escape & relative paths, and accepts absolute "<root>/data/backups".
    let esc_res = http_exchange(
        &server.addr,
        "PUT",
        "/api/backup/server/path",
        &auth_sess,
        br#"{"path":"safe/../save/bad"}"#,
    );
    assert_eq!(esc_res.status, 400, "{}", String::from_utf8_lossy(&esc_res.body));
    let rel_rejected = http_exchange(
        &server.addr,
        "PUT",
        "/api/backup/server/path",
        &auth_sess,
        br#"{"path":"data/backups"}"#,
    );
    assert_eq!(rel_rejected.status, 400, "{}", String::from_utf8_lossy(&rel_rejected.body));
    let abs_backup = temp.path().join("data").join("backups");
    let abs_body = serde_json::json!({ "path": abs_backup.to_string_lossy() }).to_string();
    let abs_res = http_json(
        &server.addr,
        "PUT",
        "/api/backup/server/path",
        &auth_sess,
        abs_body.as_bytes(),
    );
    assert!(abs_res["path"].as_str().unwrap_or("").ends_with("data/backups") || abs_res["path"].as_str().unwrap_or("").ends_with(r"data\backups"), "{abs_res}");

    // 3. POST /api/migrate/save-folder/upload rejects deflate zip bomb above cap (64 KiB) with 413.
    let mut zip_buf = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_buf));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zw.start_file(hex_str("database/database.bin"), opts).unwrap();
        zw.write_all(&vec![b'0'; 256 * 1024]).unwrap();
        zw.finish().unwrap();
    }
    assert!(zip_buf.len() < 4096, "zip payload expected compact, got {}", zip_buf.len());
    let zip_res = http_exchange(
        &server.addr,
        "POST",
        "/api/migrate/save-folder/upload",
        &[("risu-auth", jwt.as_str()), ("x-session-id", "w1-sess"), ("content-type", "application/zip")],
        &zip_buf,
    );
    assert_eq!(zip_res.status, 413, "zip bomb must fail with 413: {}", String::from_utf8_lossy(&zip_res.body));

    // 4. POST /api/chat-content/* delta missing `message` array must return 409 CHAT_DELTA_BASE_MISMATCH and keep existing messages.
    let initial_chat = serde_json::json!({ "id": "chat-1", "name": "c1", "message": [{ "role": "user", "data": "hello" }] });
    let fp = calculate_hash(&serde_json::json!({ "role": "user", "data": "hello" })).to_string();
    let _seed_chat = http_json(
        &server.addr,
        "POST",
        "/api/chat-content/c1/0",
        &[("risu-auth", jwt.as_str()), ("x-session-id", "w1-sess"), ("x-chat-id", "chat-1"), ("content-type", "application/json")],
        initial_chat.to_string().as_bytes(),
    );
    let delta_bad = http_exchange(
        &server.addr,
        "POST",
        "/api/chat-content/c1/0",
        &[
            ("risu-auth", jwt.as_str()),
            ("x-session-id", "w1-sess"),
            ("x-chat-id", "chat-1"),
            ("x-chat-base-count", "1"),
            ("x-chat-base-fp", fp.as_str()),
            ("content-type", "application/json"),
        ],
        br#"{"name":"renamed-only"}"#,
    );
    // server.cjs: a body without a `message` array is rejected (400) before
    // any delta handling, and the stored chat is left untouched.
    assert_eq!(delta_bad.status, 400, "{}", String::from_utf8_lossy(&delta_bad.body));
    let chat_after = http_exchange(
        &server.addr,
        "GET",
        "/api/chat-content/c1/0",
        &[("risu-auth", jwt.as_str()), ("x-chat-id", "chat-1")],
        b"",
    );
    assert_eq!(chat_after.status, 200);
    let decoded_after = pocketrisu_server::risu_save::decode_risu_save(&chat_after.body).unwrap();
    assert_eq!(decoded_after["message"][0]["data"], "hello");
}

#[test]
fn wave2_model_job_long_stream_and_route_hardening() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let worker = thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
                    let _ = s.flush();
                    for chunk in [b"c1-".as_slice(), b"c2-".as_slice(), b"c3-".as_slice(), b"c4".as_slice()] {
                        thread::sleep(Duration::from_millis(120));
                        let _ = s.write_all(chunk);
                        let _ = s.flush();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let temp = TempDir::new("wave2-hardening");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let doc = serde_json::json!({
            "formatversion": 2,
            "localNetworkMode": true,
            "forceReplaceUrl": format!("http://{mock_addr}/v1"),
            "characters": []
        });
        db.kv_set("database/database.bin", &pocketrisu_server::risu_save::encode_risu_save_legacy(&doc)).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let sess = http_json(
        &server.addr,
        "POST",
        "/api/session",
        &[("risu-auth", jwt.as_str()), ("x-session-id", "w2-sess")],
        b"{}",
    );
    assert_eq!(sess["ok"], true);
    let auth_sess = [("risu-auth", jwt.as_str()), ("x-session-id", "w2-sess"), ("content-type", "application/json")];

    // 1a. Active ~480ms stream within wall-clock timeoutMs(2000) finishes cleanly.
    let job = http_json(
        &server.addr,
        "POST",
        "/api/model-jobs",
        &auth_sess,
        serde_json::json!({
            "targetUrl": format!("http://{mock_addr}/v1"),
            "chatId": "long-stream-chat",
            "characterId": "long-stream-char",
            "kind": "main",
            "timeoutMs": 2000,
            "body": "stream"
        })
        .to_string()
        .as_bytes(),
    );
    let job_id = job["jobId"].as_str().unwrap();
    let stream_res = http_exchange(
        &server.addr,
        "GET",
        &format!("/api/model-jobs/{job_id}/stream"),
        &[("risu-auth", jwt.as_str())],
        b"",
    );
    assert_eq!(stream_res.status, 200);
    assert_eq!(stream_res.body, b"c1-c2-c3-c4");
    for _ in 0..30 {
        let st = http_json(&server.addr, "GET", &format!("/api/model-jobs/{job_id}"), &[("risu-auth", jwt.as_str())], b"");
        if st.get("status").and_then(|v| v.as_str()) == Some("done") {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let st = http_json(&server.addr, "GET", &format!("/api/model-jobs/{job_id}"), &[("risu-auth", jwt.as_str())], b"");
    assert_eq!(st["status"], "done", "{st}");

    // 1b. Trickle stream exceeding wall-clock timeoutMs(250) fails with a timeout error.
    let trickle_job = http_json(
        &server.addr,
        "POST",
        "/api/model-jobs",
        &auth_sess,
        serde_json::json!({
            "targetUrl": format!("http://{mock_addr}/v1"),
            "chatId": "trickle-stream-chat",
            "characterId": "trickle-stream-char",
            "kind": "main",
            "timeoutMs": 250,
            "body": "stream"
        })
        .to_string()
        .as_bytes(),
    );
    let trickle_id = trickle_job["jobId"].as_str().unwrap();
    let mut trickle_status = serde_json::Value::Null;
    for _ in 0..50 {
        let st = http_json(&server.addr, "GET", &format!("/api/model-jobs/{trickle_id}"), &[("risu-auth", jwt.as_str())], b"");
        if st.get("status").and_then(|v| v.as_str()) != Some("running") {
            trickle_status = st;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(trickle_status["status"], "failed", "{trickle_status}");
    let err_msg = trickle_status["error"].as_str().unwrap_or("");
    assert!(
        err_msg.to_ascii_lowercase().contains("timed out"),
        "expected timeout error message on wall-clock expiration, got: {trickle_status}"
    );

    // 2. Archive batch rejects non-string entries in chaIds with 400 ARCHIVE_BAD_BATCH.
    let bad_batch = http_exchange(
        &server.addr,
        "POST",
        "/api/characters/archive-batch",
        &auth_sess,
        br#"{"chaIds":["c1",123]}"#,
    );
    assert_eq!(bad_batch.status, 400, "{}", String::from_utf8_lossy(&bad_batch.body));
    let bad_json: serde_json::Value = serde_json::from_slice(&bad_batch.body).unwrap();
    assert_eq!(bad_json["code"], "ARCHIVE_BAD_BATCH");

    // 3. Asset manifest resolve rejects oversized names (>512 UTF-16 units) with 400 (server.cjs) and accepts high maxDistance safely.
    let big_name = "a".repeat(600);
    let big_res = http_exchange(
        &server.addr,
        "POST",
        "/api/asset-manifests/resolve",
        &auth_sess,
        serde_json::json!({ "owners": [], "names": [big_name] }).to_string().as_bytes(),
    );
    assert_eq!(big_res.status, 400);
    let clamped_res = http_exchange(
        &server.addr,
        "POST",
        "/api/asset-manifests/resolve",
        &auth_sess,
        br#"{"owners":[],"names":["hero.png"],"maxDistance":99999}"#,
    );
    assert_eq!(clamped_res.status, 200);

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn proxy_stream_ws_completed_job_drains_and_closes_cleanly() {
    use base64::Engine as _;

    let mock = TcpListener::bind("127.0.0.1:0").expect("bind mock target");
    let mock_addr = mock.local_addr().unwrap();
    mock.set_nonblocking(true).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let served = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let t_served = Arc::clone(&served);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match mock.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let body = b"completed-ws-body";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.write_all(body);
                    let _ = s.flush();
                    drop(s);
                    t_served.store(true, Ordering::Release);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let temp = TempDir::new("proxy-ws-done");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        let doc = serde_json::json!({
            "localNetworkMode": true,
            "forceReplaceUrl": format!("http://{mock_addr}/chat"),
            "characters": []
        });
        db.kv_set("database/database.bin", &pocketrisu_server::risu_save::encode_risu_save_legacy(&doc)).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let auth = [("risu-auth", jwt.as_str()), ("content-type", "application/json")];

    let pj = http_json(
        &server.addr,
        "POST",
        "/proxy-stream-jobs",
        &auth,
        serde_json::json!({
            "url": format!("http://{mock_addr}/chat"),
            "method": "POST",
            "bodyBase64": ""
        })
        .to_string()
        .as_bytes(),
    );
    let p_id = pj["jobId"].as_str().expect("proxy jobId").to_string();

    // Wait until upstream served & closed the connection and finish_job completed
    // WITHOUT connecting an earlier WS (since WS disconnect deletes finished jobs).
    for _ in 0..100 {
        if served.load(Ordering::Acquire) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(served.load(Ordering::Acquire), "mock upstream did not serve job");
    thread::sleep(Duration::from_millis(150));

    // Connecting WS after completion must replay buffered events and exit cleanly without hanging.
    let (mut second_ws, mut second_buf) = connect_ws(server.addr, &format!("/proxy-stream-jobs/{p_id}/ws?risu-auth={jwt}"));
    second_ws.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut saw_headers = false;
    let mut received_body = Vec::new();
    let mut saw_done = false;
    let mut saw_close = false;
    for _ in 0..16 {
        let (op, payload) = next_ws_frame(&mut second_ws, &mut second_buf);
        match op {
            1 => {
                let v: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                match v["type"].as_str() {
                    Some("upstream_headers") => saw_headers = true,
                    Some("chunk") => {
                        let chunk_b64 = v["dataBase64"].as_str().expect("chunk dataBase64");
                        received_body.extend_from_slice(&base64::engine::general_purpose::STANDARD.decode(chunk_b64).unwrap());
                    }
                    Some("done") => saw_done = true,
                    _ => {}
                }
            }
            8 => {
                saw_close = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_headers, "completed-job WS must replay upstream_headers");
    assert_eq!(received_body, b"completed-ws-body", "completed-job WS must replay chunk dataBase64");
    assert!(saw_done, "completed-job WS must replay done frame");
    assert!(saw_close, "completed-job WS must close cleanly without hanging");

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn pending_sends_caps_at_1000_and_truncates_long_ids() {
    use pocketrisu_server::model_jobs::{list_pending_sends, register_pending_send};
    use pocketrisu_server::state::AppState;

    // 1. Direct AppState check for the 1000-entry cap (avoids the 30/30s HTTP rate-limit).
    let temp = TempDir::new("pending-cap");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    let db = Arc::new(pocketrisu_server::db::open_db(&save).unwrap());
    let state = AppState::new(db, save.clone(), None);
    for i in 0..1005 {
        let chat_id = format!("chat-{i:04}");
        let (status, _) = register_pending_send(&state, &chat_id, Some(&format!("gen-{i:04}")));
        assert_eq!(status.as_u16(), 200);
    }
    let rows = list_pending_sends(&state);
    assert_eq!(rows.len(), 1000, "pending_sends must evict oldest entries past 1000");
    assert!(
        !rows.iter().any(|r| r["chatId"] == "chat-0000" || r["chatId"] == "chat-0004"),
        "oldest 5 entries should have been evicted"
    );
    assert!(rows.iter().any(|r| r["chatId"] == "chat-1004"));

    // 2. HTTP route check for 128-char truncation on chatId and generationId.
    let http_temp = TempDir::new("pending-trunc");
    let http_save = http_temp.path().join("save");
    fs::create_dir_all(&http_save).unwrap();
    let jwt = jwt_for(&http_save);
    let server = RunningServer::spawn(&["--port", "0", "--save", http_save.to_str().unwrap()], None);
    let long_chat = "c".repeat(200);
    let long_gen = "g".repeat(200);
    let created = http_json(
        &server.addr,
        "POST",
        "/api/pending-sends",
        &[("risu-auth", jwt.as_str()), ("content-type", "application/json")],
        serde_json::json!({ "chatId": long_chat, "generationId": long_gen })
            .to_string()
            .as_bytes(),
    );
    assert_eq!(created["success"], true);
    let listed = http_json(&server.addr, "GET", "/api/pending-sends", &[("risu-auth", jwt.as_str())], b"");
    let arr = listed["pendingSends"].as_array().expect("pendingSends array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["chatId"].as_str().unwrap().chars().count(), 128);
    assert_eq!(arr[0]["generationId"].as_str().unwrap().chars().count(), 128);
}

#[test]
fn manifests_conflict_and_hydration_validation() {
    use pocketrisu_server::manifests::{Activate, ManifestStore, hydrate_asset_manifests, strip_asset_manifests};
    use pocketrisu_server::risu_save::encode_risu_save_legacy;

    let temp = TempDir::new("manifests-conflict");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    let base_manifest_id = {
        let db = Arc::new(pocketrisu_server::db::open_db(&save).unwrap());
        let store = ManifestStore::new(db.clone());
        let doc = serde_json::json!({
            "formatversion": 2,
            "characters": [{
                "chaId": "c1",
                "name": "Alice",
                "additionalAssets": [["a.png", "", "png"]],
                "chats": []
            }]
        });
        let (stripped, _) = strip_asset_manifests(&db, &store, &doc, Activate::Yes).unwrap();
        db.kv_set("database/database.bin", &encode_risu_save_legacy(&stripped)).unwrap();
        store.get_live_descriptor("character", "c1").expect("descriptor").id
    };

    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let sess = http_json(
        &server.addr,
        "POST",
        "/api/session",
        &[("risu-auth", jwt.as_str()), ("x-session-id", "man-sess")],
        b"{}",
    );
    assert_eq!(sess["ok"], true);
    let auth_sess = [("risu-auth", jwt.as_str()), ("x-session-id", "man-sess"), ("content-type", "application/json")];

    let patch_ok = http_json(
        &server.addr,
        "PATCH",
        "/api/asset-manifests/owner/character/c1",
        &auth_sess,
        serde_json::json!({
            "expectedManifestId": base_manifest_id,
            "operations": [{ "type": "append", "item": ["b.png", "", "png"] }]
        })
        .to_string()
        .as_bytes(),
    );
    let updated_id = patch_ok["id"].as_str().expect("updated manifest id").to_string();
    assert_ne!(updated_id, base_manifest_id);

    // Repeating with stale expectedManifestId must return 409 Conflict with live descriptor.
    let conflict = http_exchange(
        &server.addr,
        "PATCH",
        "/api/asset-manifests/owner/character/c1",
        &auth_sess,
        serde_json::json!({
            "expectedManifestId": base_manifest_id,
            "operations": [{ "type": "append", "item": ["c.png", "", "png"] }]
        })
        .to_string()
        .as_bytes(),
    );
    assert_eq!(conflict.status, 409, "stale expectedManifestId must conflict: {}", String::from_utf8_lossy(&conflict.body));
    let conflict_json: serde_json::Value = serde_json::from_slice(&conflict.body).unwrap();
    assert_eq!(conflict_json["current"]["id"], updated_id);

    // expectedKind enforced in hydrate_asset_manifests even when ownerKind is omitted, and null sha256 fails.
    let temp2 = TempDir::new("manifests-kind");
    let save2 = temp2.path().join("save");
    fs::create_dir_all(&save2).unwrap();
    let db2 = Arc::new(pocketrisu_server::db::open_db(&save2).unwrap());
    let store2 = ManifestStore::new(db2);
    let char_desc = store2
        .put_manifest("character", "char-1", &serde_json::json!([["hero.png", "p", "png"]]), Activate::Yes)
        .unwrap();
    let wrong_slot_doc = serde_json::json!({
        "modules": [{
            "id": "m1",
            "name": "Mod1",
            "assetManifest": {
                "version": 1,
                "id": char_desc.id,
                "sha256": char_desc.sha256,
                "count": 1
            }
        }]
    });
    assert!(
        hydrate_asset_manifests(&store2, &wrong_slot_doc).is_err(),
        "module slot referencing a character manifest with omitted ownerKind must be rejected"
    );
    let null_sha_doc = serde_json::json!({
        "characters": [{
            "chaId": "char-1",
            "additionalAssetManifest": {
                "version": 1,
                "id": char_desc.id,
                "sha256": null,
                "count": 1
            }
        }]
    });
    assert!(
        hydrate_asset_manifests(&store2, &null_sha_doc).is_err(),
        "non-string null sha256 in descriptor must be rejected"
    );
}

#[test]
fn public_stats_and_supporters_reject_non_object_upstream_json() {
    use std::sync::atomic::AtomicUsize;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock update upstream");
    let mock_addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t_stop = Arc::clone(&stop);
    let supporter_hits = Arc::new(AtomicUsize::new(0));
    let t_hits = Arc::clone(&supporter_hits);
    let worker = thread::spawn(move || {
        while !t_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                    let body = if path == "/api/public-stats" {
                        "[1,2,3]".to_string()
                    } else if path == "/supporters" {
                        if t_hits.fetch_add(1, Ordering::SeqCst) == 0 {
                            "[\"bad-array\"]".to_string()
                        } else {
                            r#"{"enabled":true,"updatedAt":null,"tiers":[],"buckets":[],"supporters":[]}"#.to_string()
                        }
                    } else {
                        "{}".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
    });

    let temp = TempDir::new("non-object-json");
    let save = temp.path().join("save");
    fs::create_dir_all(&save).unwrap();
    let update_url = format!("http://{mock_addr}/check");
    let server = RunningServer::spawn_with(
        &["--port", "0", "--save", save.to_str().unwrap()],
        None,
        &[("RISU_UPDATE_URL", &update_url)],
    );

    let stats_resp = server.request("GET", "/api/public-stats");
    assert_eq!(stats_resp.status, 502, "non-object public-stats JSON must return 502: {:?}", stats_resp.body);

    let supp_bad = server.request("GET", "/api/supporters");
    assert_eq!(supp_bad.status, 502, "non-object supporters JSON must return 502: {:?}", supp_bad.body);

    // Confirm 502 response was not cached and subsequent valid object returns 200.
    let supp_ok = server.request("GET", "/api/supporters");
    assert_eq!(supp_ok.status, 200, "subsequent valid supporters JSON must succeed: {:?}", supp_ok.body);
    let parsed: serde_json::Value = serde_json::from_str(&supp_ok.body).unwrap();
    assert_eq!(parsed["enabled"], true);

    stop.store(true, Ordering::SeqCst);
    let _ = worker.join();
}

#[test]
fn remaining_409_mutual_exclusion_gates() {
    use pocketrisu_server::risu_save::encode_risu_save_legacy;
    use pocketrisu_server::routes::build_app;
    use pocketrisu_server::state::AppState;

    // 1. Live streaming POST /api/backup/import holds import_in_progress=true without holding patch_lock.
    let temp = TempDir::new("gates-409");
    let save = temp.path().join("save");
    let bkp_dir = temp.path().join("backups");
    fs::create_dir_all(&save).unwrap();
    fs::create_dir_all(&bkp_dir).unwrap();
    let doc = serde_json::json!({
        "formatversion": 2,
        "characters": [{ "chaId": "c1", "name": "Alice", "chats": [] }]
    });
    let encoded_db = encode_risu_save_legacy(&doc);
    {
        let db = pocketrisu_server::db::open_db(&save).unwrap();
        db.kv_set("database/database.bin", &encoded_db).unwrap();
        db.kv_set("config/server-backup-path", bkp_dir.to_str().unwrap().as_bytes()).unwrap();
    }
    let jwt = jwt_for(&save);
    let server = RunningServer::spawn(&["--port", "0", "--save", save.to_str().unwrap()], Some(temp.path()));
    let sess = http_json(
        &server.addr,
        "POST",
        "/api/session",
        &[("risu-auth", jwt.as_str()), ("x-session-id", "gate-sess")],
        b"{}",
    );
    assert_eq!(sess["ok"], true);

    let mut import_stream = TcpStream::connect_timeout(&server.addr, Duration::from_secs(5)).expect("connect import");
    let mut partial_frame = Vec::new();
    partial_frame.extend_from_slice(&5u32.to_le_bytes());
    partial_frame.extend_from_slice(b"a.png");
    partial_frame.extend_from_slice(&4096u32.to_le_bytes());
    partial_frame.extend_from_slice(b"PARTIAL");
    let total_cl = 4 + 5 + 4 + 4096;
    let req_head = format!(
        "POST /api/backup/import HTTP/1.1\r\nHost: {}\r\nrisu-auth: {}\r\nx-session-id: gate-sess\r\nContent-Type: application/octet-stream\r\nContent-Length: {total_cl}\r\n\r\n",
        server.addr, jwt
    );
    import_stream.write_all(req_head.as_bytes()).unwrap();
    import_stream.write_all(&partial_frame).unwrap();
    import_stream.flush().unwrap();

    let db_hex = hex_str("database/database.bin");
    let mut active = false;
    for _ in 0..40 {
        let probe = http_exchange(
            &server.addr,
            "GET",
            "/api/read",
            &[("risu-auth", jwt.as_str()), ("file-path", db_hex.as_str())],
            b"",
        );
        if probe.status == 409 {
            active = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(active, "streaming import did not activate import_in_progress gate");

    type GatedCall<'a> = (&'a str, &'a str, Vec<(&'a str, String)>, &'a [u8]);
    let gated_calls: Vec<GatedCall<'_>> = vec![
        ("GET", "/api/backup/export", vec![("risu-auth", jwt.clone())], b""),
        ("GET", "/api/read", vec![("risu-auth", jwt.clone()), ("file-path", db_hex.clone())], b""),
        ("POST", "/api/write", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("file-path", db_hex.clone()), ("content-type", "application/octet-stream".into())], &encoded_db),
        ("POST", "/api/db/wal-checkpoint", vec![("risu-auth", jwt.clone()), ("content-type", "application/json".into())], b"{}"),
        ("POST", "/api/db/assets/purge-orphans", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], b"{}"),
        ("POST", "/api/db/assets/auto-sweep", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], b"{}"),
        ("POST", "/api/db/archive/purge-orphans", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], b"{}"),
        ("POST", "/api/characters/c1/archive", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], b"{}"),
        ("POST", "/api/characters/archive-batch", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], br#"{"chaIds":["c1"]}"#),
        ("POST", "/api/characters/c1/activate", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], b"{}"),
        ("DELETE", "/api/characters/c1/archive", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into())], b""),
        ("POST", "/api/db/snapshots/restore", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], br#"{"filename":"s1"}"#),
        ("POST", "/api/db/optimize", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into())], b""),
        ("POST", "/api/db/chunks/gc", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into())], b""),
        ("POST", "/api/backup/server/restore", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], br#"{"filename":"b1.risup"}"#),
        ("POST", "/api/migrate/save-folder/execute", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/json".into())], br#"{"path":"/tmp"}"#),
        ("POST", "/api/migrate/save-folder/upload", vec![("risu-auth", jwt.clone()), ("x-session-id", "gate-sess".into()), ("content-type", "application/zip".into())], b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
    ];
    for (method, path, hdrs, body) in &gated_calls {
        let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp = http_exchange(&server.addr, method, path, &refs, body);
        assert_eq!(resp.status, 409, "{method} {path} must return 409 during import_in_progress: {}", String::from_utf8_lossy(&resp.body));
    }
    drop(import_stream);

    // 2. Confirm inlay_compress and server_backup_in_progress flags trigger the same 409 gates cleanly.
    let temp2 = TempDir::new("gates-flags");
    let save2 = temp2.path().join("save");
    fs::create_dir_all(&save2).unwrap();
    {
        let db2 = pocketrisu_server::db::open_db(&save2).unwrap();
        db2.kv_set("database/database.bin", &encoded_db).unwrap();
    }
    let jwt2 = jwt_for(&save2);
    let db2 = Arc::new(pocketrisu_server::db::open_db(&save2).unwrap());
    let state2 = AppState::new(db2, save2.clone(), None);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let app_addr = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_app(state2.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });
        addr
    });
    let sess2 = http_json(
        &app_addr,
        "POST",
        "/api/session",
        &[("risu-auth", jwt2.as_str()), ("x-session-id", "flag-sess")],
        b"{}",
    );
    assert_eq!(sess2["ok"], true);

    for flag_name in ["inlay_compress", "server_backup_in_progress"] {
        if flag_name == "inlay_compress" {
            state2.inlay_compress.store(true, Ordering::Release);
        } else {
            state2.server_backup_in_progress.store(true, Ordering::Release);
        }
        for (method, path, extra_hdrs, body) in [
            ("GET", "/api/backup/export", vec![], b"" as &[u8]),
            ("GET", "/api/read", vec![("file-path", db_hex.as_str())], b""),
            ("POST", "/api/write", vec![("x-session-id", "flag-sess"), ("file-path", db_hex.as_str()), ("content-type", "application/octet-stream")], &encoded_db),
            ("POST", "/api/db/wal-checkpoint", vec![], b""),
            ("POST", "/api/db/optimize", vec![("x-session-id", "flag-sess")], b""),
            ("POST", "/api/db/chunks/gc", vec![("x-session-id", "flag-sess")], b""),
            ("POST", "/api/db/snapshots/restore", vec![("x-session-id", "flag-sess"), ("content-type", "application/json")], br#"{"filename":"s1"}"#),
            ("POST", "/api/backup/server/restore", vec![("x-session-id", "flag-sess"), ("content-type", "application/json")], br#"{"filename":"b1.risup"}"#),
            ("POST", "/api/migrate/save-folder/upload", vec![("x-session-id", "flag-sess"), ("content-type", "application/zip")], b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"),
        ] {
            let mut hdrs = vec![("risu-auth", jwt2.as_str())];
            hdrs.extend(extra_hdrs);
            let resp = http_exchange(&app_addr, method, path, &hdrs, body);
            assert_eq!(resp.status, 409, "{method} {path} must return 409 while {flag_name} active");
        }
        state2.inlay_compress.store(false, Ordering::Release);
        state2.server_backup_in_progress.store(false, Ordering::Release);
    }
}
