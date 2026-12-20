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
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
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
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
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
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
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
        let now = pocketrisu_server::state::now_ms();
        let job = Arc::new(pocketrisu_server::state::ProxyJob {
            id: job_id.clone(),
            target: format!("{}/echo", upstream.base_url),
            kind: "POST".to_string(),
            created_at: now,
            updated_at: std::sync::atomic::AtomicU64::new(now),
            cleanup_at: std::sync::atomic::AtomicU64::new(0),
            timeout_ms: pocketrisu_server::proxy_stream::PROXY_STREAM_DEFAULT_TIMEOUT_MS,
            heartbeat_sec: pocketrisu_server::proxy_stream::PROXY_STREAM_DEFAULT_HEARTBEAT_SEC,
            state: std::sync::atomic::AtomicU8::new(0),
            bytes: std::sync::atomic::AtomicU64::new(0),
            notify: Arc::new(tokio::sync::Notify::new()),
            abort: tokio_util::sync::CancellationToken::new(),
            inner: tokio::sync::Mutex::new(pocketrisu_server::state::ProxyJobInner {
                clients: Vec::new(),
                events: Vec::new(),
                bytes: 0,
            }),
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

fn create_dir_link(target: &std::path::Path, link: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

fn create_file_link(target: &std::path::Path, link: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

struct SpawnedBinServer {
    _tmp: TempDir,
    child: std::process::Child,
    base_url: String,
    jwt: String,
    session_cookie: String,
    _stdout_thread: std::thread::JoinHandle<()>,
    _stderr_thread: std::thread::JoinHandle<()>,
}

impl Drop for SpawnedBinServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl SpawnedBinServer {
    async fn spawn(label: &str, extra_env: &[(&str, &str)]) -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let tmp = TempDir::new(label);
        let save_dir = tmp.0.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        std::fs::write(save_dir.join("__password"), "test-secret-pw").unwrap();

        let bin = env!("CARGO_BIN_EXE_pocketrisu-server");
        let mut cmd = Command::new(bin);
        cmd.current_dir(&tmp.0)
            .args(["--port", "0", "--save", save_dir.to_str().unwrap()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().expect("spawn pocketrisu-server");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_c = Arc::clone(&stderr_buf);
        let stderr_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 {
                    break;
                }
                if let Ok(mut g) = stderr_c.lock() {
                    g.push_str(&line);
                }
                line.clear();
            }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        let stdout_thread = std::thread::spawn(move || {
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

        let (n, line) = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|e| {
                let err_out = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
                let _ = child.kill();
                let _ = child.wait();
                panic!("server boot timed out ({e}): {err_out:?}")
            })
            .expect("read startup line");
        assert!(n > 0, "server exited early before startup line");
        let addr_str = line
            .trim()
            .strip_prefix("listening on http://")
            .unwrap_or_else(|| panic!("unexpected startup line: {line:?}"));
        let addr: SocketAddr = addr_str.parse().expect("parse socket addr");
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        pocketrisu_server::state::ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let login_res = client
            .post(format!("{base_url}/api/login"))
            .json(&json!({ "password": "test-secret-pw" }))
            .send()
            .await
            .unwrap();
        assert_eq!(login_res.status(), StatusCode::OK);
        let login_body: Value = login_res.json().await.unwrap();
        let jwt = login_body["token"].as_str().unwrap().to_string();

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
        let session_cookie = set_cookie.split(';').next().unwrap_or("").to_string();
        assert!(session_cookie.starts_with("risu-session="));

        Self {
            _tmp: tmp,
            child,
            base_url,
            jwt,
            session_cookie,
            _stdout_thread: stdout_thread,
            _stderr_thread: stderr_thread,
        }
    }

    fn root(&self) -> &std::path::Path {
        &self._tmp.0
    }
}

async fn raw_http_status(addr: SocketAddr, method: &str, path: &str, extra_headers: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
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
async fn hub_proxy_rejects_malformed_paths_enforces_ssrf_dns_pinning_and_bounds_redirects() {
    use pocketrisu_server::proxy_stream::hub_proxy_with;
    use std::collections::HashSet;
    use std::net::{IpAddr, Ipv4Addr};

    let srv = start_test_server("hub-proxy").await;
    for bad_path in [
        "/hub-proxy//evil.example/secret",
        "/hub-proxy/a//b",
        "/hub-proxy/%5cevil.example/secret",
        "/hub-proxy/foo%0d%0aBar:baz",
        "/hub-proxy/foo%00bar",
    ] {
        let status = raw_http_status(srv.addr, "GET", bad_path, "").await;
        assert_eq!(status, 400, "expected 400 for {bad_path}");
    }

    let secret = start_secret_server().await;
    let upstream = start_echo_server(secret.base_url.clone(), None).await;
    let hub_port = url::Url::parse(&upstream.base_url).unwrap().port().unwrap();
    let hub_origin = format!("http://hub-test.invalid:{hub_port}");

    let empty_local = || HashSet::new();

    // Blocked private/metadata DNS targets when allow_private_origins is None.
    for blocked_ip in ["127.0.0.1", "169.254.169.254"] {
        let ip: IpAddr = blocked_ip.parse().unwrap();
        let resp = hub_proxy_with(
            srv.state.clone(),
            &hub_origin,
            axum::http::Method::GET,
            HeaderMap::new(),
            "/hub-proxy/echo".parse().unwrap(),
            axum::body::Body::empty(),
            None,
            move |_, _| async move { Ok(vec![ip]) },
            empty_local,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "expected 400 for DNS -> {blocked_ip}");
    }
    assert_eq!(secret.hits.load(Ordering::SeqCst), 0);

    // Allow synthetic hub origin via DNS-pinned client (PinnedClientCache).
    let mut allowed = HashSet::new();
    allowed.insert(hub_origin.clone());

    let mut req_headers = HeaderMap::new();
    req_headers.insert("cookie", axum::http::HeaderValue::from_static("risu-session=leak-me"));
    req_headers.insert("risu-auth", axum::http::HeaderValue::from_static("local-jwt"));
    req_headers.insert("x-risu-node-path", axum::http::HeaderValue::from_static("http://127.0.0.1/secret"));
    req_headers.insert("x-session-id", axum::http::HeaderValue::from_static("sess-1"));
    req_headers.insert("x-user-active", axum::http::HeaderValue::from_static("1"));
    req_headers.insert("referer", axum::http::HeaderValue::from_static("http://localhost:16177/"));
    req_headers.insert("x-risuai-info", axum::http::HeaderValue::from_static("kept"));

    let echo_resp = hub_proxy_with(
        srv.state.clone(),
        &hub_origin,
        axum::http::Method::GET,
        req_headers,
        "/hub-proxy/echo".parse().unwrap(),
        axum::body::Body::empty(),
        Some(&allowed),
        |_, _| async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) },
        empty_local,
    )
    .await;
    assert_eq!(echo_resp.status(), StatusCode::OK);
    assert_eq!(
        echo_resp.headers().get("content-security-policy").and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        echo_resp.headers().get("x-content-type-options").and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let body_bytes = axum::body::to_bytes(echo_resp.into_body(), 1024 * 1024).await.unwrap();
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(body_json["ok"], true);
    let upstream_hdrs = upstream.last_headers.lock().unwrap().clone();
    for stripped in ["cookie", "risu-auth", "x-risu-node-path", "x-session-id", "x-user-active", "referer"] {
        assert!(
            !upstream_hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case(stripped)),
            "header {stripped} must be stripped"
        );
    }
    assert!(upstream_hdrs.iter().any(|(k, v)| k.eq_ignore_ascii_case("x-risuai-info") && v == "kept"));
    assert!(upstream_hdrs.iter().any(|(k, v)| k.eq_ignore_ascii_case("origin") && v == &hub_origin));

    // Same-origin redirect succeeds.
    let ok_redir = hub_proxy_with(
        srv.state.clone(),
        &hub_origin,
        axum::http::Method::GET,
        HeaderMap::new(),
        "/hub-proxy/redirect-ok".parse().unwrap(),
        axum::body::Body::empty(),
        Some(&allowed),
        |_, _| async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) },
        empty_local,
    )
    .await;
    assert_eq!(ok_redir.status(), StatusCode::OK);

    // Cross-origin redirect refused with 502 and no Location leak.
    let cross_redir = hub_proxy_with(
        srv.state.clone(),
        &hub_origin,
        axum::http::Method::GET,
        HeaderMap::new(),
        "/hub-proxy/redirect-secret".parse().unwrap(),
        axum::body::Body::empty(),
        Some(&allowed),
        |_, _| async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) },
        empty_local,
    )
    .await;
    assert_eq!(cross_redir.status(), StatusCode::BAD_GATEWAY);
    assert!(cross_redir.headers().get("location").is_none());
    assert_eq!(secret.hits.load(Ordering::SeqCst), 0);

    // Redirect loop bounded by HUB_PROXY_MAX_REDIRECTS.
    let loop_redir = hub_proxy_with(
        srv.state.clone(),
        &hub_origin,
        axum::http::Method::GET,
        HeaderMap::new(),
        "/hub-proxy/redirect-loop".parse().unwrap(),
        axum::body::Body::empty(),
        Some(&allowed),
        |_, _| async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) },
        empty_local,
    )
    .await;
    assert_eq!(loop_redir.status(), StatusCode::BAD_GATEWAY);

    // DNS rebinding on same-origin redirect hop -> 502.
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&lookup_calls);
    let rebind_redir = hub_proxy_with(
        srv.state.clone(),
        &hub_origin,
        axum::http::Method::GET,
        HeaderMap::new(),
        "/hub-proxy/redirect-ok".parse().unwrap(),
        axum::body::Body::empty(),
        Some(&allowed),
        move |_, _| {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
                } else {
                    Ok(vec!["169.254.169.254".parse::<IpAddr>().unwrap()])
                }
            }
        },
        empty_local,
    )
    .await;
    assert_eq!(rebind_redir.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(lookup_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn backup_path_confinement_allowed_roots_and_symlink_guards() {
    let srv = SpawnedBinServer::spawn("backup-conf", &[]).await;
    let outside = TempDir::new("backup-outside");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let system_dir = if cfg!(windows) {
        std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string())
    } else {
        "/etc".to_string()
    };

    let mut bad_paths = vec![
        "relative/backups".to_string(),
        srv.root().join("..").join("escaped-backups").to_string_lossy().into_owned(),
        format!("{}/bad\0dir", srv.root().display()),
        srv.root().join("server").join("backups").to_string_lossy().into_owned(),
        srv.root().join("dist").join("backups").to_string_lossy().into_owned(),
        srv.root().join("scripts").join("backups").to_string_lossy().into_owned(),
        srv.root().join("bin").join("backups").to_string_lossy().into_owned(),
        srv.root().join("node_modules").join("backups").to_string_lossy().into_owned(),
        srv.root().join(".update-tmp").join("backups").to_string_lossy().into_owned(),
        srv.root().join("save").join("backups").to_string_lossy().into_owned(),
        system_dir,
        outside.0.join("arbitrary-dir").to_string_lossy().into_owned(),
    ];

    let dir_escape_link = srv.root().join("escape-dir-link");
    if create_dir_link(&outside.0, &dir_escape_link) {
        bad_paths.push(dir_escape_link.join("backups").to_string_lossy().into_owned());
    } else {
        #[cfg(unix)]
        panic!("POSIX directory symlink failed");
    }

    #[cfg(unix)]
    {
        let dangling_escape_link = srv.root().join("dangling-dir-link");
        std::os::unix::fs::symlink(outside.0.join("does-not-exist"), &dangling_escape_link)
            .expect("POSIX dangling symlink failed");
        bad_paths.push(dangling_escape_link.to_string_lossy().into_owned());
        bad_paths.push(
            dangling_escape_link
                .join("backups")
                .to_string_lossy()
                .into_owned(),
        );
    }

    for bad in &bad_paths {
        let res = client
            .put(format!("{}/api/backup/server/path", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .json(&json!({ "path": bad }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad}");
    }

    // Type-confused JSON array rejected with 400.
    let array_res = client
        .put(format!("{}/api/backup/server/path", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": [srv.root().join("data").join("backups").to_string_lossy()] }))
        .send()
        .await
        .unwrap();
    assert_eq!(array_res.status(), StatusCode::BAD_REQUEST);

    // Valid in-tree directory succeeds and emits ratelimit-limit header.
    let valid_dir = srv.root().join("data").join("backups");
    let ok_res = client
        .put(format!("{}/api/backup/server/path", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": valid_dir.to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_res.status(), StatusCode::OK);
    assert!(ok_res.headers().get("ratelimit-limit").is_some());

    // Backup file traversal & filename validation.
    for bad_name in ["..%2Frisu-backup-1.bin", "..%5Crisu-backup-1.bin", "not-a-backup.bin"] {
        let dl = client
            .get(format!("{}/api/backup/server/download/{bad_name}", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(dl.status(), StatusCode::BAD_REQUEST, "download {bad_name}");

        let del = client
            .delete(format!("{}/api/backup/server/{bad_name}", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::BAD_REQUEST, "delete {bad_name}");
    }

    let restore_array = client
        .post(format!("{}/api/backup/server/restore", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "filename": ["risu-backup-1.bin"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(restore_array.status(), StatusCode::BAD_REQUEST);

    // Missing valid backup filename -> 404.
    assert_eq!(
        client
            .get(format!("{}/api/backup/server/download/risu-backup-999999.bin", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .delete(format!("{}/api/backup/server/risu-backup-999999.bin", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{}/api/backup/server/restore", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .json(&json!({ "filename": "risu-backup-999999.bin" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Valid regular backup file is listed, downloaded, and deleted.
    let regular_file = valid_dir.join("risu-backup-1000.bin");
    std::fs::write(&regular_file, b"regular-backup-payload").unwrap();

    // Symlink inside backups dir pointing to outside file must be excluded & rejected.
    let outside_secret = outside.0.join("secret.bin");
    std::fs::write(&outside_secret, b"secret-do-not-leak").unwrap();
    let symlink_backup = valid_dir.join("risu-backup-2000.bin");
    let has_file_symlink = create_file_link(&outside_secret, &symlink_backup);
    #[cfg(unix)]
    assert!(has_file_symlink, "POSIX file symlink creation failed");

    let list_res = client
        .get(format!("{}/api/backup/server/list", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(list_res.status(), StatusCode::OK);
    let list_json: Value = list_res.json().await.unwrap();
    let names: Vec<&str> = list_json["backups"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["filename"].as_str())
        .collect();
    assert!(names.contains(&"risu-backup-1000.bin"));
    if has_file_symlink {
        assert!(!names.contains(&"risu-backup-2000.bin"));
    }

    let dl_ok = client
        .get(format!("{}/api/backup/server/download/risu-backup-1000.bin", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(dl_ok.status(), StatusCode::OK);
    assert_eq!(dl_ok.bytes().await.unwrap().as_ref(), b"regular-backup-payload");

    let del_ok = client
        .delete(format!("{}/api/backup/server/risu-backup-1000.bin", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .send()
        .await
        .unwrap();
    assert_eq!(del_ok.status(), StatusCode::OK);

    if has_file_symlink {
        assert_eq!(
            client
                .get(format!("{}/api/backup/server/download/risu-backup-2000.bin", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .header("cookie", &srv.session_cookie)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .delete(format!("{}/api/backup/server/risu-backup-2000.bin", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .header("cookie", &srv.session_cookie)
                .header("x-session-id", "primary-session")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!("{}/api/backup/server/restore", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .header("cookie", &srv.session_cookie)
                .header("x-session-id", "primary-session")
                .json(&json!({ "filename": "risu-backup-2000.bin" }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(std::fs::read(&outside_secret).unwrap(), b"secret-do-not-leak");
    }

    // Separate server with POCKETRISU_ALLOWED_BACKUP_ROOTS permits configured extra root only.
    let allowed_root = TempDir::new("allowed-backup-root");
    let srv2 = SpawnedBinServer::spawn(
        "backup-allowed-root",
        &[(
            "POCKETRISU_ALLOWED_BACKUP_ROOTS",
            allowed_root.0.to_str().unwrap(),
        )],
    )
    .await;

    let ok_extra = client
        .put(format!("{}/api/backup/server/path", srv2.base_url))
        .header("risu-auth", &srv2.jwt)
        .header("cookie", &srv2.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": allowed_root.0.join("custom").to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_extra.status(), StatusCode::OK);

    let denied_other = client
        .put(format!("{}/api/backup/server/path", srv2.base_url))
        .header("risu-auth", &srv2.jwt)
        .header("cookie", &srv2.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": outside.0.join("nope").to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_other.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn save_folder_migration_confines_paths_and_skips_symlinks() {
    let srv = SpawnedBinServer::spawn("mig-conf", &[]).await;
    let outside = TempDir::new("mig-outside");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let valid_dir = srv.root().join("legacy-save");
    std::fs::create_dir_all(&valid_dir).unwrap();
    std::fs::write(valid_dir.join(hex_encode("assets/ok.txt")), b"hello-ok").unwrap();
    std::fs::write(
        valid_dir.join(hex_encode("database/database.bin")),
        risu_save::encode_risu_save_legacy(&json!({ "characters": [] })),
    )
    .unwrap();

    let outside_secret = outside.0.join("outside.bin");
    std::fs::write(&outside_secret, b"leaked-secret").unwrap();
    let sym_hex = valid_dir.join(hex_encode("assets/leaked.txt"));
    let has_file_symlink = create_file_link(&outside_secret, &sym_hex);
    #[cfg(unix)]
    assert!(has_file_symlink, "POSIX file symlink failed");

    let ok_scan = client
        .post(format!("{}/api/migrate/save-folder/scan", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": valid_dir.to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_scan.status(), StatusCode::OK);
    let scan_body: Value = ok_scan.json().await.unwrap();
    assert_eq!(scan_body["count"], 2);

    let mut bad_dirs = vec![
        json!(outside.0.to_string_lossy()),
        json!(srv.root().join("..").join("outside").to_string_lossy()),
        json!([valid_dir.to_string_lossy()]),
    ];
    let dir_link = srv.root().join("escape-mig");
    if create_dir_link(&outside.0, &dir_link) {
        bad_dirs.push(json!(dir_link.to_string_lossy()));
    } else {
        #[cfg(unix)]
        panic!("POSIX directory symlink failed");
    }

    for bad in bad_dirs {
        let scan_res = client
            .post(format!("{}/api/migrate/save-folder/scan", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .json(&json!({ "path": bad }))
            .send()
            .await
            .unwrap();
        assert_eq!(scan_res.status(), StatusCode::BAD_REQUEST, "scan {bad}");

        let exec_res = client
            .post(format!("{}/api/migrate/save-folder/execute", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .json(&json!({ "path": bad }))
            .send()
            .await
            .unwrap();
        assert_eq!(exec_res.status(), StatusCode::BAD_REQUEST, "execute {bad}");
    }

    // Execute on valid_dir imports only regular hex file and skips symlinked outside file.
    let exec_ok = client
        .post(format!("{}/api/migrate/save-folder/execute", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": valid_dir.to_string_lossy() }))
        .send()
        .await
        .unwrap();
    assert_eq!(exec_ok.status(), StatusCode::OK);
    let exec_json: Value = exec_ok.json().await.unwrap();
    assert_eq!(exec_json["imported"], 2);

    let read_ok = client
        .get(format!("{}/api/read", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("file-path", hex_encode("assets/ok.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(read_ok.bytes().await.unwrap().as_ref(), b"hello-ok");

    if has_file_symlink {
        let read_leaked = client
            .get(format!("{}/api/read", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("file-path", hex_encode("assets/leaked.txt"))
            .send()
            .await
            .unwrap();
        assert!(read_leaked.bytes().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn model_jobs_rejects_traversal_ids_and_enforces_rate_limits() {
    let srv = start_test_server("mj-sec").await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let long_id = "a".repeat(129);
    for bad_id in ["..%2Fescape", "bad.id", long_id.as_str()] {
        assert_eq!(
            client
                .get(format!("{}/api/model-jobs/{bad_id}", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "GET {bad_id}"
        );
        assert_eq!(
            client
                .get(format!("{}/api/model-jobs/{bad_id}/stream", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "stream {bad_id}"
        );
        assert_eq!(
            client
                .post(format!("{}/api/model-jobs/{bad_id}/claim", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .header("x-session-id", "primary-session")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "claim {bad_id}"
        );
        assert_eq!(
            client
                .delete(format!("{}/api/model-jobs/{bad_id}", srv.base_url))
                .header("risu-auth", &srv.jwt)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "delete {bad_id}"
        );
        let ws_headers = format!(
            "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nrisu-auth: {}\r\n",
            srv.jwt
        );
        assert_eq!(
            raw_http_status(
                srv.addr,
                "GET",
                &format!("/api/model-jobs/{bad_id}/ws"),
                &ws_headers
            )
            .await,
            400,
            "ws {bad_id}"
        );
    }

    // Separate server to verify 600 req/min rate limit without colliding with other requests.
    let rl_srv = start_test_server("mj-rl").await;
    for i in 0..600 {
        let res = client
            .get(format!("{}/api/model-jobs?active=1", rl_srv.base_url))
            .header("risu-auth", &rl_srv.jwt)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "request {i}");
        assert_eq!(
            res.headers().get("ratelimit-limit").and_then(|v| v.to_str().ok()),
            Some("600")
        );
    }
    let over = client
        .get(format!("{}/api/model-jobs?active=1", rl_srv.base_url))
        .header("risu-auth", &rl_srv.jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(over.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        over.headers().get("ratelimit-limit").and_then(|v| v.to_str().ok()),
        Some("600")
    );
}

#[tokio::test]
async fn termux_notify_enforces_peer_loopback_rejects_forwarded_and_rate_limits() {
    pocketrisu_server::state::ensure_rustls_crypto_provider();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Served WITHOUT ConnectInfo -> must fail closed with 403 even without forwarding headers.
    {
        let tmp = TempDir::new("termux-no-ci");
        let save_dir = tmp.0.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let db_handle = Arc::new(db::open_db(&save_dir).unwrap());
        let state = AppState::new(db_handle, save_dir, None);
        let jwt = auth::create_server_jwt(&state.jwt_secret.lock().unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = routes::build_app(state);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let res = client
            .post(format!("http://127.0.0.1:{}/api/termux-notify", addr.port()))
            .header("risu-auth", &jwt)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        handle.abort();
    }

    // 2. Non-loopback peer ConnectInfo without forwarding headers -> must fail with 403.
    {
        let tmp = TempDir::new("termux-remote-ci");
        let save_dir = tmp.0.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let db_handle = Arc::new(db::open_db(&save_dir).unwrap());
        let state = AppState::new(db_handle, save_dir, None);
        let jwt = auth::create_server_jwt(&state.jwt_secret.lock().unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = routes::build_app(state).layer(axum::middleware::from_fn(
            |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    SocketAddr::from(([203, 0, 113, 5], 54321)),
                ));
                next.run(req).await
            },
        ));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let res = client
            .post(format!("http://127.0.0.1:{}/api/termux-notify", addr.port()))
            .header("risu-auth", &jwt)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        handle.abort();
    }

    // 3. Real loopback ConnectInfo: rejects forwarded headers and caps at 30 req / 30s.
    let srv = start_test_server("termux-loop").await;
    for (hdr, val) in [
        ("x-forwarded-for", "203.0.113.5"),
        ("x-forwarded-for", "127.0.0.1, 203.0.113.5"),
        ("x-real-ip", "203.0.113.5"),
    ] {
        let res = client
            .post(format!("{}/api/termux-notify", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header(hdr, val)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "expected 403 for {hdr}: {val}");
        assert_eq!(
            res.headers().get("ratelimit-limit").and_then(|v| v.to_str().ok()),
            Some("30")
        );
    }

    // Clean direct loopback request (4th..=30th) passes loopback check and gets ratelimit-limit: 30.
    for i in 4..=30 {
        let res = client
            .post(format!("{}/api/termux-notify", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_ne!(res.status(), StatusCode::FORBIDDEN, "req {i} should pass loopback");
        assert_ne!(res.status(), StatusCode::TOO_MANY_REQUESTS, "req {i} within limit");
        if std::env::var("PREFIX").unwrap_or_default().is_empty() {
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        assert_eq!(
            res.headers().get("ratelimit-limit").and_then(|v| v.to_str().ok()),
            Some("30")
        );
    }

    // 31st request exceeds 30 / 30s limit.
    let blocked = client
        .post(format!("{}/api/termux-notify", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        blocked.headers().get("ratelimit-limit").and_then(|v| v.to_str().ok()),
        Some("30")
    );
}

#[tokio::test]
async fn inlay_path_allowlist_enforcement_and_symlink_rejection() {
    // Spawn with POCKETRISU_ALLOWED_INLAY_ROOTS pointing to an allowed root
    let allowed_root = TempDir::new("inlay-allowed");
    let outside = TempDir::new("inlay-outside");
    let env_val = allowed_root.0.to_string_lossy().to_string();
    let srv = SpawnedBinServer::spawn(
        "inlay-allow",
        &[("POCKETRISU_ALLOWED_INLAY_ROOTS", &env_val)],
    )
    .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Outside directory (not in allowed roots, not inside server root) -> 400
    let res = client
        .put(format!("{}/api/inlays/path", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": outside.0.to_string_lossy(), "migrate": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST, "outside dir should be 400");

    // Allowed root child -> 200
    let custom_dir = allowed_root.0.join("my-inlays");
    let res = client
        .put(format!("{}/api/inlays/path", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": custom_dir.to_string_lossy(), "migrate": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "allowed root child should be 200");

    // Symlink inside allowed_root pointing outside -> 400
    let link = allowed_root.0.join("evil-link");
    if create_dir_link(&outside.0, &link) {
        let res = client
            .put(format!("{}/api/inlays/path", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .json(&json!({ "path": link.join("inlays").to_string_lossy(), "migrate": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "symlink escape should be 400");
    } else {
        #[cfg(unix)]
        panic!("POSIX directory symlink failed");
    }

    // Dangling symlink inside allowed_root pointing outside -> 400 (#78 parity)
    #[cfg(unix)]
    {
        let dangling_link = allowed_root.0.join("dangling-evil-link");
        std::os::unix::fs::symlink(outside.0.join("does-not-exist"), &dangling_link)
            .expect("POSIX dangling symlink failed");
        let res = client
            .put(format!("{}/api/inlays/path", srv.base_url))
            .header("risu-auth", &srv.jwt)
            .header("cookie", &srv.session_cookie)
            .header("x-session-id", "primary-session")
            .json(&json!({ "path": dangling_link.to_string_lossy(), "migrate": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "dangling symlink escape should be 400");
    }

    // Reset to default -> 200
    let res = client
        .put(format!("{}/api/inlays/path", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "reset": true, "migrate": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn inlay_path_without_allowed_roots_rejects_outside() {
    // Spawn WITHOUT POCKETRISU_ALLOWED_INLAY_ROOTS
    let srv = SpawnedBinServer::spawn("inlay-noallow", &[]).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let outside = TempDir::new("inlay-noallow-out");
    let res = client
        .put(format!("{}/api/inlays/path", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": outside.0.to_string_lossy(), "migrate": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST, "outside dir without allowlist should be 400");

    // Subfolder inside server root succeeds
    let sub_dir = srv.root().join("data").join("inlays");
    let res = client
        .put(format!("{}/api/inlays/path", srv.base_url))
        .header("risu-auth", &srv.jwt)
        .header("cookie", &srv.session_cookie)
        .header("x-session-id", "primary-session")
        .json(&json!({ "path": sub_dir.to_string_lossy(), "migrate": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "inside server root should be 200");
}

#[test]
fn copy_inlay_directory_skips_symlinks_integration() {
    let dir = TempDir::new("inlay-copy");
    let dst = TempDir::new("inlay-copy-dst");
    let outside = TempDir::new("inlay-copy-out");

    pocketrisu_server::inlay::write_inlay_file(&dir.0, "ok", "png", b"ok-bytes", None).unwrap();

    let outside_file = outside.0.join("evil.png");
    std::fs::write(&outside_file, b"leaked").unwrap();
    let link = dir.0.join("evil.png");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_file, &link).unwrap();
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_file(&outside_file, &link).is_err() {
            // Symlinks may need admin on Windows; skip
            let _ = std::fs::remove_dir_all(&dir.0);
            let _ = std::fs::remove_dir_all(&dst.0);
            let _ = std::fs::remove_dir_all(&outside.0);
            return;
        }
    }

    let (migrated, skipped, sources) =
        pocketrisu_server::inlay::copy_inlay_directory(&dir.0, &dst.0).unwrap();
    assert_eq!(migrated, 2); // ok.png + ok.meta.json
    assert_eq!(skipped, 0);
    assert!(pocketrisu_server::inlay::read_inlay_file(&dst.0, "ok").is_some());
    assert!(pocketrisu_server::inlay::read_inlay_file(&dst.0, "evil").is_none());

    pocketrisu_server::inlay::cleanup_migrated_inlay_source(&dir.0, &sources);
}
