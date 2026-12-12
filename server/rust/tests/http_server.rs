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
    "POCKETRISU_DEPLOYMENT_TYPE",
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
            .recv_timeout(Duration::from_secs(5))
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

    fn request(&self, method: &str, path: &str) -> HttpResponse {
        self.request_with(method, path, &[])
    }

    fn request_with(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> HttpResponse {
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(3))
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
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(3))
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

    let api_get = server.request("GET", "/api/read");
    assert_eq!(api_get.status, 404);
    api_get.assert_not_html();

    let api_post = server.request("POST", "/api/write");
    assert_eq!(api_post.status, 404);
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

    let server = RunningServer::spawn(&["--port", "0", "--dist", dist.to_str().unwrap()], None);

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
    assert_eq!(api_get.status, 404);
    api_get.assert_not_html();

    let api_post = server.request("POST", "/api/write");
    assert_eq!(api_post.status, 404);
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
    let server = RunningServer::spawn_with(
        &["--port", "0", "--host", "0.0.0.0"],
        None,
        &[("POCKETRISU_ALLOW_NON_LOOPBACK", "1")],
    );
    assert_eq!(server.addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    assert_eq!(server.request("GET", "/healthz").status, 200);
}

#[test]
fn host_env_honoured_only_when_loopback_or_opted_in() {
    let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
    let output = Command::new(bin)
        .args(["--port", "0"])
        .env("HOST", "0.0.0.0")
        .output()
        .expect("run binary with HOST=0.0.0.0");
    assert!(!output.status.success(), "HOST=0.0.0.0 must be refused without opt-in");

    let server = RunningServer::spawn_with(
        &["--port", "0"],
        None,
        &[("HOST", "0.0.0.0"), ("POCKETRISU_ALLOW_NON_LOOPBACK", "true")],
    );
    assert_eq!(server.addr.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    assert_eq!(server.request("GET", "/healthz").status, 200);

    // Shells export HOST as a hostname; unparseable values are ignored, like PORT.
    let server = RunningServer::spawn_with(&["--port", "0"], None, &[("HOST", "pocketrisu.local")]);
    assert_eq!(server.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
}

#[test]
fn serves_https_with_explicit_tls_cert_and_key() {
    let (crt, key) = tls_fixtures();
    assert!(crt.exists() && key.exists(), "committed TLS fixtures must exist");
    let server = RunningServer::spawn_with(
        &[
            "--port", "0",
            "--tls-cert", crt.to_str().unwrap(),
            "--tls-key", key.to_str().unwrap(),
            "--allow-non-loopback",
        ],
        None,
        &[],
    );

    let ca = fs::read(&crt).expect("read fixture certificate");
    let health = tls_request(server.addr, &ca, "GET", "/healthz");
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
    let server = RunningServer::spawn(
        &[
            "--port", "0",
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
    let server = RunningServer::spawn_with(
        &["--port", "0"],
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

    let disabled = RunningServer::spawn_with(&["--port", "0"], None, &[("RISU_UPDATE_CHECK", "false")]);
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
    let server = RunningServer::spawn_with(&["--port", "0"], None, &[("RISU_UPDATE_URL", url.as_str())]);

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
