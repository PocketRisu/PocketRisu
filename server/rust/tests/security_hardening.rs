use axum::{
    extract::State as AxumState,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use pocketrisu_server::{auth, db, risu_save, routes, state::AppState};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("prust-sec-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestServer {
    _tmp: TempDir,
    state: Arc<AppState>,
    addr: SocketAddr,
    base_url: String,
    jwt: String,
    session_cookie: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_test_server(label: &str) -> TestServer {
    let tmp = TempDir::new(label);
    let save_dir = tmp.0.join("save");
    std::fs::create_dir_all(&save_dir).unwrap();
    std::fs::write(save_dir.join("__password"), "test-secret-pw").unwrap();

    let shared_db = Arc::new(db::open_db(&save_dir).expect("open db"));
    let state = AppState::new(shared_db, save_dir, None);
    let app = routes::build_app(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    state.port.store(addr.port(), Ordering::Relaxed);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let secret = state.jwt_secret.lock().unwrap().clone();
    let jwt = auth::create_server_jwt(&secret);
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let sess_res = client
        .post(format!("{base_url}/api/session"))
        .header("risu-auth", &jwt)
        .header("x-session-id", "primary-session")
        .send()
        .await
        .unwrap();
    assert_eq!(sess_res.status(), StatusCode::OK);
    let set_cookie = sess_res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let session_cookie = set_cookie
        .split(';')
        .next()
        .unwrap_or("")
        .to_string();
    assert!(session_cookie.starts_with("risu-session="));

    TestServer {
        _tmp: tmp,
        state,
        addr,
        base_url,
        jwt,
        session_cookie,
        handle,
    }
}

async fn write_db_config(srv: &TestServer, db_obj: Value) {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let hex_key = hex_encode("database/database.bin");
    let encoded = risu_save::encode_risu_save_legacy(&db_obj);
    let res = client
        .post(format!("{}/api/write", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .header("file-path", hex_key)
        .header("content-type", "application/octet-stream")
        .body(encoded)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

fn hex_encode(s: &str) -> String {
    s.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn pct(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

struct MockUpstream {
    base_url: String,
    hits: Arc<AtomicUsize>,
    last_headers: Arc<Mutex<Vec<(String, String)>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_secret_server() -> MockUpstream {
    let hits = Arc::new(AtomicUsize::new(0));
    let last_headers = Arc::new(Mutex::new(Vec::new()));
    let hits_c = hits.clone();
    let app = Router::new().fallback(any(move || {
        let hits = hits_c.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, "internal-secret")
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockUpstream {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        hits,
        last_headers,
        handle,
    }
}

async fn start_echo_server(secret_base: String, peer_base: Option<String>) -> MockUpstream {
    #[derive(Clone)]
    struct EchoState {
        secret_base: String,
        peer_base: Option<String>,
        hits: Arc<AtomicUsize>,
        last_headers: Arc<Mutex<Vec<(String, String)>>>,
    }

    let hits = Arc::new(AtomicUsize::new(0));
    let last_headers = Arc::new(Mutex::new(Vec::new()));
    let st = EchoState {
        secret_base,
        peer_base,
        hits: hits.clone(),
        last_headers: last_headers.clone(),
    };

    let app = Router::new()
        .fallback(any(
            |AxumState(st): AxumState<EchoState>, uri: axum::http::Uri, headers: HeaderMap| async move {
                st.hits.fetch_add(1, Ordering::SeqCst);
                let hdrs: Vec<(String, String)> = headers
                    .iter()
                    .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
                    .collect();
                *st.last_headers.lock().unwrap() = hdrs.clone();

                let redirect = |loc: String| {
                    let mut res = (StatusCode::FOUND, "").into_response();
                    res.headers_mut().insert(
                        axum::http::header::LOCATION,
                        axum::http::HeaderValue::from_str(&loc).unwrap(),
                    );
                    res
                };

                match uri.path() {
                    "/redirect-ok" => redirect("/echo".to_string()),
                    "/redirect-secret" => redirect(format!("{}/secret", st.secret_base)),
                    "/redirect-peer" => {
                        let target = st.peer_base.clone().unwrap_or_else(|| "/echo".to_string());
                        redirect(format!("{target}/echo"))
                    }
                    "/redirect-metadata-v4" => redirect("http://169.254.169.254/latest/meta-data/".to_string()),
                    "/redirect-metadata-v6" => redirect("http://[fd00:ec2::254]/latest/meta-data/".to_string()),
                    "/redirect-metadata-dot" => redirect("http://metadata.google.internal./computeMetadata/v1/".to_string()),
                    "/redirect-loop" => redirect("/redirect-loop".to_string()),
                    _ => Json(json!({ "ok": true, "headers": hdrs })).into_response(),
                }
            },
        ))
        .with_state(st);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockUpstream {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        hits,
        last_headers,
        handle,
    }
}

#[tokio::test]
async fn delete_proxy_stream_job_requires_auth() {
    let srv = start_test_server("del-psj-auth").await;
    let secret = start_secret_server().await;
    let upstream = start_echo_server(secret.base_url.clone(), None).await;

    write_db_config(
        &srv,
        json!({
            "characters": [],
            "localNetworkMode": true,
            "forceReplaceUrl": format!("{}/echo", upstream.base_url)
        }),
    )
    .await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Insert a synthetic active proxy job directly so it stays present for DELETE checks.
    let job_id = "job-auth-check-1".to_string();
    {
        let job = Arc::new(pocketrisu_server::state::ProxyJob {
            id: job_id.clone(),
            target: format!("{}/echo", upstream.base_url),
            kind: "POST".to_string(),
            created_at: pocketrisu_server::state::now_ms(),
            state: std::sync::atomic::AtomicU8::new(0),
            bytes: std::sync::atomic::AtomicU64::new(0),
            notify: Arc::new(tokio::sync::Notify::new()),
            abort: tokio::sync::Mutex::new(None),
            events: tokio::sync::Mutex::new(Vec::new()),
            done: Arc::new(tokio::sync::Notify::new()),
        });
        srv.state.proxy_jobs.jobs.lock().await.push(job);
    }

    // 1. Unauthenticated DELETE must be rejected and must NOT remove the job.
    let unauth = client
        .delete(format!("{}/proxy-stream-jobs/{job_id}", srv.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::BAD_REQUEST);
    assert_eq!(srv.state.proxy_jobs.jobs.lock().await.len(), 1);

    // 2. Invalid JWT DELETE must be rejected and must NOT remove the job.
    let bad_jwt = client
        .delete(format!("{}/proxy-stream-jobs/{job_id}", srv.base_url))
        .header("risu-auth", "invalid.jwt.token")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_jwt.status(), StatusCode::BAD_REQUEST);
    assert_eq!(srv.state.proxy_jobs.jobs.lock().await.len(), 1);

    // 3. Authenticated DELETE succeeds and removes the job.
    let ok = client
        .delete(format!("{}/proxy-stream-jobs/{job_id}", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(srv.state.proxy_jobs.jobs.lock().await.len(), 0);
}

#[tokio::test]
async fn newly_protected_routes_enforce_csrf_and_active_session() {
    let srv = start_test_server("route-auth-parity").await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Cross-origin POST /api/db/flush rejected with 403 even with a valid session cookie.
    let evil_flush = client
        .post(format!("{}/api/db/flush", srv.base_url))
        .header("cookie", &srv.session_cookie)
        .header("origin", "https://evil.example")
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(evil_flush.status(), StatusCode::FORBIDDEN);

    // Same-host POST /api/db/flush succeeds with valid session cookie.
    let ok_flush = client
        .post(format!("{}/api/db/flush", srv.base_url))
        .header("cookie", &srv.session_cookie)
        .header("origin", &srv.base_url)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(ok_flush.status(), StatusCode::OK);

    // "primary-session" already holds the session lock (registered by POST /api/session in start_test_server).
    // A different session ID ("stale-session") must be rejected with 423 Locked.

    // POST /api/model-jobs/{id}/claim rejects stale session with 423 Locked, and allows active session through to 404.
    let stale_claim = client
        .post(format!("{}/api/model-jobs/nonexistent/claim", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("x-session-id", "stale-session")
        .send()
        .await
        .unwrap();
    assert_eq!(stale_claim.status(), StatusCode::LOCKED);

    let active_claim = client
        .post(format!("{}/api/model-jobs/nonexistent/claim", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("x-session-id", "primary-session")
        .send()
        .await
        .unwrap();
    assert_eq!(active_claim.status(), StatusCode::NOT_FOUND);

    // POST /api/migrate/save-folder/cleanup/{scan,execute} reject stale session with 423 Locked.
    for path in ["/api/migrate/save-folder/cleanup/scan", "/api/migrate/save-folder/cleanup/execute"] {
        let res = client
            .post(format!("{}{path}", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("x-session-id", "stale-session")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::LOCKED, "expected 423 for stale session on {path}");
    }
}

#[tokio::test]
async fn state_client_does_not_auto_follow_redirects() {
    let srv = start_test_server("client-no-redirect").await;
    let secret = start_secret_server().await;
    let upstream = start_echo_server(secret.base_url.clone(), None).await;

    let resp = srv
        .state
        .client
        .get(format!("{}/redirect-secret", upstream.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(secret.hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn proxy_ssrf_local_network_mode_and_redirect_hop_guards() {
    let srv = start_test_server("proxy-ssrf").await;
    let secret = start_secret_server().await;
    let upstream2 = start_echo_server(secret.base_url.clone(), None).await;
    let upstream = start_echo_server(secret.base_url.clone(), Some(upstream2.base_url.clone())).await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Without localNetworkMode enabled, /proxy2 blocks loopback targets by default.
    let blocked_default = client
        .get(format!("{}/proxy2", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("risu-url", pct(&format!("{}/echo", upstream.base_url)))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_default.status(), StatusCode::BAD_REQUEST);

    // Enable persisted localNetworkMode with upstream + upstream2 and attempted metadata URLs.
    write_db_config(
        &srv,
        json!({
            "characters": [],
            "localNetworkMode": true,
            "forceReplaceUrl": format!("{}/v1", upstream.base_url),
            "ollamaURL": format!("{}/v1", upstream2.base_url),
            "customModels": [
                { "url": "http://169.254.169.254/latest/meta-data/" },
                { "url": "http://[fd00:ec2::254]/latest/meta-data/" },
                { "url": "http://metadata.google.internal./computeMetadata/v1/" }
            ]
        }),
    )
    .await;

    // Legacy /proxy ALWAYS blocks loopback/private even when localNetworkMode is enabled.
    let legacy_proxy = client
        .get(format!("{}/proxy", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("risu-url", pct(&format!("{}/echo", upstream.base_url)))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_proxy.status(), StatusCode::BAD_REQUEST);

    // /proxy2 allows configured local origin and strips risu-auth & cookie.
    let ok_proxy2 = client
        .post(format!("{}/proxy2", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", "risu-session=leak-me")
        .header("risu-url", pct(&format!("{}/echo", upstream.base_url)))
        .body("ping")
        .send()
        .await
        .unwrap();
    assert_eq!(ok_proxy2.status(), StatusCode::OK);
    let received = upstream.last_headers.lock().unwrap().clone();
    assert!(!received.iter().any(|(k, _)| k.eq_ignore_ascii_case("risu-auth")));
    assert!(!received.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie")));

    // /proxy2 blocks unconfigured local origin (secret) and PocketRisu's own port.
    for unconfigured in [
        format!("{}/secret", secret.base_url),
        format!("http://127.0.0.1:{}/api/test_auth", srv.addr.port()),
        format!("http://[::ffff:127.0.0.1]:{}/api/read", srv.addr.port()),
    ] {
        let res = client
            .get(format!("{}/proxy2", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("risu-url", pct(&unconfigured))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "expected 400 for {unconfigured}");
    }
    assert_eq!(secret.hits.load(Ordering::SeqCst), 0);

    // Cloud metadata, link-local, trailing-dot, IPv4-mapped IPv6, and obfuscated IPv4 are ALWAYS blocked on /proxy and /proxy2.
    for route in ["/proxy", "/proxy2"] {
        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.169.254./latest/meta-data/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[fd00:0ec2:0:0:0:0:0:0254]/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[::ffff:a9fe:a9fe]/latest/meta-data/",
            "http://[::ffff:100.100.100.200]/",
            "http://[fe80::1]/",
            "http://metadata.google.internal./computeMetadata/v1/",
            "http://metadata.google.internal../computeMetadata/v1/",
            "http://localhost.:8080/api",
            "http://0x7f000001:8080/",
            "http://2130706433:8080/",
            "http://0xa9fea9fe/latest/meta-data/",
        ] {
            let res = client
                .get(format!("{}{route}", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .header("risu-url", pct(target))
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{route} -> {target}");
        }
    }

    // Safe same-origin redirect within configured origin succeeds.
    let ok_redirect = client
        .get(format!("{}/proxy2", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("risu-url", pct(&format!("{}/redirect-ok", upstream.base_url)))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_redirect.status(), StatusCode::OK);

    // Cross-origin redirect between two configured origins strips credentials/custom headers.
    let cross_origin_redirect = client
        .get(format!("{}/proxy2", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("risu-url", pct(&format!("{}/redirect-peer", upstream.base_url)))
        .header(
            "risu-header",
            pct(&json!({
                "accept": "application/json",
                "authorization": "Bearer upstream-secret",
                "x-provider-token": "secret-token"
            })
            .to_string()),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin_redirect.status(), StatusCode::OK);
    let peer_hdrs = upstream2.last_headers.lock().unwrap().clone();
    assert!(peer_hdrs.iter().any(|(k, v)| k.eq_ignore_ascii_case("accept") && v == "application/json"));
    assert!(!peer_hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")));
    assert!(!peer_hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-provider-token")));

    // risu-redirect: manual rejects redirects with 502 and does not leak Location.
    let manual = client
        .get(format!("{}/proxy2", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("risu-url", pct(&format!("{}/redirect-ok", upstream.base_url)))
        .header("risu-redirect", "manual")
        .send()
        .await
        .unwrap();
    assert_eq!(manual.status(), StatusCode::BAD_GATEWAY);
    assert!(manual.headers().get("location").is_none());

    // Redirects to unconfigured local port, IPv4/IPv6 metadata, trailing-dot metadata, and redirect loops are blocked with 502.
    for path in [
        "/redirect-secret",
        "/redirect-metadata-v4",
        "/redirect-metadata-v6",
        "/redirect-metadata-dot",
        "/redirect-loop",
    ] {
        let res = client
            .get(format!("{}/proxy2", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("risu-url", pct(&format!("{}{path}", upstream.base_url)))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY, "redirect {path}");
    }
    assert_eq!(secret.hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn model_jobs_and_proxy_stream_jobs_enforce_ssrf_and_no_redirects() {
    let srv = start_test_server("jobs-ssrf").await;
    let secret = start_secret_server().await;
    let upstream = start_echo_server(secret.base_url.clone(), None).await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Without localNetworkMode, both /api/model-jobs and /proxy-stream-jobs reject loopback targets.
    let mj_blocked = client
        .post(format!("{}/api/model-jobs", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .json(&json!({
            "chatId": "chat-1",
            "targetUrl": format!("{}/echo", upstream.base_url),
            "method": "POST"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(mj_blocked.status(), StatusCode::BAD_REQUEST);

    let psj_blocked = client
        .post(format!("{}/proxy-stream-jobs", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .json(&json!({
            "url": format!("{}/echo", upstream.base_url),
            "method": "POST"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(psj_blocked.status(), StatusCode::BAD_REQUEST);

    // Enable localNetworkMode for upstream only.
    write_db_config(
        &srv,
        json!({
            "characters": [],
            "localNetworkMode": true,
            "forceReplaceUrl": format!("{}/echo", upstream.base_url)
        }),
    )
    .await;

    // /api/model-jobs still rejects unconfigured local port, metadata, trailing-dot, IPv4-mapped IPv6, and self-port.
    for blocked in [
        format!("{}/secret", secret.base_url),
        format!("http://127.0.0.1:{}/api/read", srv.addr.port()),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://[fd00:ec2::254]/latest/meta-data/".to_string(),
        "http://[::ffff:127.0.0.1]:8080/".to_string(),
        "http://metadata.google.internal./".to_string(),
    ] {
        let res = client
            .post(format!("{}/api/model-jobs", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .json(&json!({
                "chatId": "chat-blocked",
                "targetUrl": blocked,
                "method": "POST"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "model-jobs must block {blocked}");
    }

    // /api/model-jobs to configured upstream that returns 302 -> secret must NOT follow redirect!
    let created = client
        .post(format!("{}/api/model-jobs", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .json(&json!({
            "chatId": "chat-redir",
            "targetUrl": format!("{}/redirect-secret", upstream.base_url),
            "method": "POST"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let body: Value = created.json().await.unwrap();
    let job_id = body["jobId"].as_str().unwrap().to_string();

    // Wait briefly for run_job to finish and verify upstreamStatus == 302 and secret was never touched.
    let mut final_status = 0i64;
    for _ in 0..40 {
        let row = client
            .get(format!("{}/api/model-jobs/{job_id}", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        if row["status"].as_str() != Some("running") {
            final_status = row["upstreamStatus"].as_i64().unwrap_or(0);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(final_status, 302);
    assert_eq!(secret.hits.load(Ordering::SeqCst), 0);

    // /proxy-stream-jobs rejects unconfigured secret & link-local, allows configured upstream.
    let psj_secret = client
        .post(format!("{}/proxy-stream-jobs", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .json(&json!({ "url": format!("{}/secret", secret.base_url), "method": "POST" }))
        .send()
        .await
        .unwrap();
    assert_eq!(psj_secret.status(), StatusCode::BAD_REQUEST);

    let psj_ok = client
        .post(format!("{}/proxy-stream-jobs", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .json(&json!({ "url": format!("{}/echo", upstream.base_url), "method": "POST" }))
        .send()
        .await
        .unwrap();
    assert_eq!(psj_ok.status(), StatusCode::OK);
}

async fn post_db_flush_with_host_origin(
    addr: SocketAddr,
    session_cookie: &str,
    host: &str,
    origin: &str,
) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST /api/db/flush HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\nCookie: {session_cookie}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let resp = String::from_utf8_lossy(&buf);
    let status_line = resp.lines().next().unwrap_or("");
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("unexpected HTTP response: {resp}"))
}

#[tokio::test]
async fn same_host_csrf_normalizes_default_ports_and_rejects_mismatches() {
    let srv = start_test_server("csrf-default-ports").await;

    for (host, origin) in [
        ("example.com:443", "https://example.com"),
        ("example.com", "https://example.com:443"),
        ("example.com:80", "http://example.com"),
        ("[::1]:443", "https://[::1]"),
    ] {
        let status = post_db_flush_with_host_origin(srv.addr, &srv.session_cookie, host, origin).await;
        assert_eq!(status, 200, "expected 200 for Host={host} Origin={origin}");
    }

    for (host, origin) in [
        ("example.com:8443", "https://example.com"),
        ("example.com:443", "http://example.com"),
        ("[::1]:8443", "https://[::1]"),
        ("example.com:443", "https://evil.example"),
        ("example.com:443", "ftp://example.com"),
        ("user@example.com:443", "https://example.com"),
    ] {
        let status = post_db_flush_with_host_origin(srv.addr, &srv.session_cookie, host, origin).await;
        assert_eq!(status, 403, "expected 403 for Host={host} Origin={origin}");
    }
}

#[tokio::test]
async fn pinned_client_cache_preserves_dns_pinning_and_ssrf_redirect_blocking() {
    use pocketrisu_server::proxy_stream::{
        send_safe_upstream_request, SafeUpstreamError, SafeUpstreamRequest, ValidatedOutboundTarget,
    };
    use std::net::{IpAddr, Ipv4Addr};

    let srv = start_test_server("pinned-cache").await;
    let secret = start_secret_server().await;
    let upstream_a = start_echo_server(secret.base_url.clone(), None).await;
    let upstream_b = start_echo_server(secret.base_url.clone(), None).await;

    let port_a = url::Url::parse(&upstream_a.base_url).unwrap().port().unwrap();
    let port_b = url::Url::parse(&upstream_b.base_url).unwrap().port().unwrap();

    let make_pinned = |port: u16, path: &str| ValidatedOutboundTarget {
        url: url::Url::parse(&format!("http://pinned-test.invalid:{port}{path}")).unwrap(),
        host_for_resolve: "pinned-test.invalid".to_string(),
        normalized_host: "pinned-test.invalid".to_string(),
        port,
        addrs: vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)],
        is_literal_ip: false,
    };

    // Repeated requests to the same host + pinned IP:port succeed without OS DNS.
    for _ in 0..2 {
        let resp = send_safe_upstream_request(
            &srv.state,
            SafeUpstreamRequest {
                target: make_pinned(port_a, "/echo"),
                method: axum::http::Method::GET,
                headers: Vec::new(),
                body: None,
                timeout: std::time::Duration::from_secs(5),
                max_redirects: 5,
                reject_redirects: false,
                allow_private_origins: None,
                exclude_port: srv.addr.port(),
            },
        )
        .await
        .expect("pinned request to upstream_a must succeed");
        assert_eq!(resp.status(), StatusCode::OK);
    }
    assert_eq!(upstream_a.hits.load(Ordering::SeqCst), 2);

    // Same synthetic hostname pinned to a different port routes to upstream_b, not stale upstream_a.
    let resp_b = send_safe_upstream_request(
        &srv.state,
        SafeUpstreamRequest {
            target: make_pinned(port_b, "/echo"),
            method: axum::http::Method::GET,
            headers: Vec::new(),
            body: None,
            timeout: std::time::Duration::from_secs(5),
            max_redirects: 5,
            reject_redirects: false,
            allow_private_origins: None,
            exclude_port: srv.addr.port(),
        },
    )
    .await
    .expect("pinned request to upstream_b must succeed");
    assert_eq!(resp_b.status(), StatusCode::OK);
    assert_eq!(upstream_b.hits.load(Ordering::SeqCst), 1);
    assert_eq!(upstream_a.hits.load(Ordering::SeqCst), 2);

    // Cached pinned client still disables auto-redirects and enforces per-hop SSRF validation.
    for redirect_path in ["/redirect-secret", "/redirect-metadata-v4"] {
        let err = send_safe_upstream_request(
            &srv.state,
            SafeUpstreamRequest {
                target: make_pinned(port_a, redirect_path),
                method: axum::http::Method::GET,
                headers: Vec::new(),
                body: None,
                timeout: std::time::Duration::from_secs(5),
                max_redirects: 5,
                reject_redirects: false,
                allow_private_origins: None,
                exclude_port: srv.addr.port(),
            },
        )
        .await
        .expect_err("redirect to internal/metadata target must be blocked");
        assert!(matches!(err, SafeUpstreamError::Ssrf(_)), "expected Ssrf error for {redirect_path}");
    }
    assert_eq!(secret.hits.load(Ordering::SeqCst), 0);
}
