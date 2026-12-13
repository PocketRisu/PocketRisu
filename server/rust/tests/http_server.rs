use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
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

impl RunningServer {
    fn spawn(args: &[&str], current_dir: Option<&Path>) -> Self {
        let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
        let mut cmd = Command::new(bin);
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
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

        let prefix = "listening on http://";
        let trimmed = line.trim();
        let addr_str = trimmed
            .strip_prefix(prefix)
            .unwrap_or_else(|| panic!("unexpected startup line: {trimmed:?}"));
        let addr: SocketAddr = addr_str
            .parse()
            .unwrap_or_else(|e| panic!("invalid listen addr {addr_str:?}: {e}"));
        assert_eq!(
            addr.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "server must bind strictly to IPv4 loopback 127.0.0.1"
        );

        Self {
            child,
            addr,
            _stdout_thread: stdout_thread,
            _stderr_thread: stderr_thread,
        }
    }

    fn request(&self, method: &str, path: &str) -> HttpResponse {
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(3))
            .expect("connect to loopback server");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .expect("set write timeout");

        let extra_header = if method == "GET" || method == "HEAD" {
            ""
        } else {
            "Content-Length: 0\r\n"
        };
        let raw_req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n{extra_header}Connection: close\r\n\r\n",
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
