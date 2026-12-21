use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, WebSocketUpgrade};
use axum::extract::Path as AxumPath;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use pocketrisu_desktop_lib::bridge::{
    start_bridge, AssetSource, BridgeOptions, BRIDGE_HOP_HEADER, DESKTOP_TOKEN_HEADER,
};
use pocketrisu_desktop_lib::config::{
    backend_cookie_prefix, backend_cookie_prefix_with_salt, deterministic_port_for_backend,
    load_saved_config, persist_backend_port, save_config,
};
use serde_json::{json, Value};
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungsteniteMsg;

/// Test clients use the bridge TLS policy: reqwest is built with `rustls-no-provider` on
/// non-Windows targets, so a plain `reqwest::Client::new()` has no crypto provider.
fn test_client_builder() -> reqwest::ClientBuilder {
    pocketrisu_desktop_lib::probe::configure_client_tls(reqwest::Client::builder(), None).unwrap()
}

async fn spawn_mock_server(router: Router) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

fn build_mock_pocketrisu_backend(session_value: &str) -> Router {
    let valid_session = Arc::new(session_value.to_string());
    let session_for_post = Arc::clone(&valid_session);
    let session_for_asset = Arc::clone(&valid_session);

    Router::new()
        .route(
            "/api/test_auth",
            get(|| async { Json(json!({ "status": "incorrect" })) }),
        )
        .route(
            "/api/asset-manifests/stats",
            get(|| async { Json(json!({ "total": 0 })) }),
        )
        .route(
            "/api/risu-account/config",
            get(|| async { Json(json!({ "enabled": true })) }),
        )
        .route(
            "/api/echo-cookie",
            get(|headers: HeaderMap| async move {
                let cookie = headers
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Json(json!({ "cookie": cookie }))
            }),
        )
        .route(
            "/api/session",
            post(move |headers: HeaderMap| {
                let token = Arc::clone(&session_for_post);
                async move {
                    let auth = headers
                        .get("risu-auth")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != "valid-jwt" {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "Invalid Signature" })),
                        )
                            .into_response();
                    }
                    let cookie = format!(
                        "risu-session={}; HttpOnly; SameSite=Strict; Secure; Domain=risu.example.com; Max-Age=604800; Path=/",
                        token
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::SET_COOKIE, cookie)
                        .body(Body::from(r#"{"ok":true}"#))
                        .unwrap()
                }
            }),
        )
        .route(
            "/api/asset/{hex}",
            get(move |headers: HeaderMap| {
                let expected = Arc::clone(&session_for_asset);
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !cookie.contains(&format!("risu-session={}", expected)) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "image/png")
                        .body(Body::from(vec![0x89, 0x50, 0x4E, 0x47]))
                        .unwrap()
                }
            }),
        )
        .route(
            "/api/read",
            get(|headers: HeaderMap| async move {
                let fp = headers
                    .get("file-path")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Response::builder()
                    .status(StatusCode::OK)
                    .header("x-db-etag", "etag-12345")
                    .header("x-echo-file-path", fp)
                    .body(Body::from(vec![1u8, 2, 3, 4]))
                    .unwrap()
            }),
        )
        .route(
            "/api/model-jobs/{id}/stream",
            get(|| async {
                let chunks = vec![
                    Ok::<_, std::io::Error>(axum::body::Bytes::from("data: chunk-1\n\n")),
                    Ok::<_, std::io::Error>(axum::body::Bytes::from("data: chunk-2\n\n")),
                ];
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .header("x-model-job-upstream-status", "200")
                    .body(Body::from_stream(futures_util::stream::iter(chunks)))
                    .unwrap()
            }),
        )
        .route(
            "/proxy-stream-jobs/{id}/ws",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    let _ = socket
                        .send(Message::Text("{\"type\":\"job_accepted\"}".into()))
                        .await;
                    if let Some(Ok(Message::Text(text))) = socket.next().await {
                        let _ = socket.send(Message::Text(format!("echo:{text}").into())).await;
                    }
                })
            }),
        )
}

fn build_mock_limited_rust_server() -> Router {
    Router::new().route(
        "/healthz",
        get(|| async { Json(json!({ "status": "ok" })) }),
    )
}

fn create_temp_dist() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("index.html"),
        "<!DOCTYPE html><html><head><title>PocketRisu</title></head><body><div id=\"app\"></div></body></html>",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("assets")).unwrap();
    fs::write(
        dir.path().join("assets").join("app.js"),
        "console.log('pocketrisu');",
    )
    .unwrap();
    dir
}

fn extract_cookie_pair(set_cookie: &str) -> String {
    set_cookie
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

#[tokio::test]
async fn detects_limited_rust_backend_and_redirects_to_setup() {
    let rust_proto_addr = spawn_mock_server(build_mock_limited_rust_server()).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{rust_proto_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // GET / must redirect to setup on the isolated control origin when pointed at limited Rust server
    let root_resp = client
        .get(format!("{}/", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::FOUND);
    assert_eq!(
        root_resp.headers().get(header::LOCATION).unwrap(),
        &format!("{}/__desktop/setup", bridge.control_base_url)
    );

    // App origin must NOT expose desktop control endpoints
    let app_setup_resp = client
        .get(format!("{}/__desktop/setup", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(app_setup_resp.status(), StatusCode::NOT_FOUND);
    let app_status_resp = client
        .get(format!("{}/__desktop/api/status", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(app_status_resp.status(), StatusCode::NOT_FOUND);

    // Status API on the isolated control origin reports limited_rust_backend explicitly
    let status_json: Value = client
        .get(format!("{}/__desktop/api/status", bridge.control_base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status_json["probe"]["kind"], "limited_rust_backend");
    assert_eq!(status_json["probe"]["statusCode"], 404);
}

#[tokio::test]
async fn switches_backend_via_protected_setup_api_and_proxies_auth_assets_sse_and_ws() {
    let backend_addr =
        spawn_mock_server(build_mock_pocketrisu_backend("mock-session-cookie-value")).await;
    let backend_url = format!("http://{backend_addr}");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    // Start pointed at an unreachable port first
    let dead_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://127.0.0.1:{dead_port}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // 1. Unreachable backend redirects to control origin's /__desktop/setup
    let root_resp = client
        .get(format!("{}/", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::FOUND);
    assert_eq!(
        root_resp.headers().get(header::LOCATION).unwrap(),
        &format!("{}/__desktop/setup", bridge.control_base_url)
    );

    // 2. Setup page renders on control origin without exposing the mutation token.
    let setup_resp = client
        .get(format!("{}/__desktop/setup", bridge.control_base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);
    assert_eq!(
        setup_resp.headers().get(header::X_FRAME_OPTIONS).unwrap(),
        "DENY"
    );
    assert!(setup_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("default-src 'none'"));
    let setup_html = setup_resp.text().await.unwrap();
    assert!(!setup_html.contains(&bridge.desktop_token));

    // 3. Desktop config mutation rejects missing token, missing Origin, and cross-origin requests
    let no_token = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_token.status(), StatusCode::FORBIDDEN);

    let missing_origin = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);

    let cross_origin = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, "https://evil.example")
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

    // 4. Valid config update persists backend.json and returns backend's dedicated stable origin
    let saved_resp = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": &backend_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved_resp.status(), StatusCode::OK);
    let saved_json: Value = saved_resp.json().await.unwrap();
    assert_eq!(saved_json["probe"]["kind"], "compatible");
    assert_eq!(saved_json["probe"]["authStatus"], "incorrect");
    assert!(config_dir.path().join("backend.json").is_file());

    let target_origin = saved_json["targetOrigin"].as_str().unwrap().to_string();
    assert_ne!(target_origin, bridge.base_url);
    assert_eq!(bridge.active_base_url(), target_origin);

    // 5. GET / on the new backend's stable origin serves packaged index.html with injected globals
    let index_resp = client
        .get(format!("{target_origin}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);
    let index_html = index_resp.text().await.unwrap();
    assert!(index_html.contains("globalThis.__NODE__ = true"));
    assert!(index_html.contains("globalThis.__PATCH_SYNC__ = true"));
    assert!(index_html.contains("globalThis.__POCKETRISU_DESKTOP__ = true"));

    // Static frontend asset served from packaged dist
    let js_resp = client
        .get(format!("{target_origin}/assets/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);
    assert_eq!(js_resp.text().await.unwrap(), "console.log('pocketrisu');");

    // 1.18.0 API routes proxy cleanly
    let manifests_resp = client
        .get(format!("{target_origin}/api/asset-manifests/stats"))
        .send()
        .await
        .unwrap();
    assert_eq!(manifests_resp.status(), StatusCode::OK);
    let account_cfg_resp = client
        .get(format!("{target_origin}/api/risu-account/config"))
        .send()
        .await
        .unwrap();
    assert_eq!(account_cfg_resp.status(), StatusCode::OK);

    // 6. Session cookie issuance namespaces cookie per backend and strips Secure/Domain
    let session_resp = client
        .post(format!("{target_origin}/api/session"))
        .header(header::ORIGIN, &target_origin)
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(session_resp.status(), StatusCode::OK);
    let set_cookie = session_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cookie_salt = load_saved_config(config_dir.path())
        .and_then(|cfg| cfg.cookie_salt)
        .unwrap();
    let expected_prefix = backend_cookie_prefix_with_salt(&cookie_salt, &backend_url);
    assert!(set_cookie.starts_with(&format!(
        "{expected_prefix}risu-session=mock-session-cookie-value"
    )));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(!set_cookie.to_ascii_lowercase().contains("secure"));
    assert!(!set_cookie.to_ascii_lowercase().contains("domain="));

    let namespaced_cookie_pair = extract_cookie_pair(&set_cookie);

    // 7. Cookie-authenticated asset request unwraps namespaced cookie cleanly
    let asset_resp = client
        .get(format!("{target_origin}/api/asset/6173736574"))
        .header(header::COOKIE, &namespaced_cookie_pair)
        .send()
        .await
        .unwrap();
    assert_eq!(asset_resp.status(), StatusCode::OK);
    assert_eq!(
        asset_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        asset_resp.bytes().await.unwrap().as_ref(),
        &[0x89, 0x50, 0x4E, 0x47]
    );

    // 8. Custom headers (file-path, x-db-etag) preserved on /api/read
    let read_resp = client
        .get(format!("{target_origin}/api/read"))
        .header("file-path", "6461746162617365")
        .send()
        .await
        .unwrap();
    assert_eq!(read_resp.status(), StatusCode::OK);
    assert_eq!(read_resp.headers().get("x-db-etag").unwrap(), "etag-12345");
    assert_eq!(
        read_resp.headers().get("x-echo-file-path").unwrap(),
        "6461746162617365"
    );

    // 9. SSE streaming preserves headers and chunks
    let sse_resp = client
        .get(format!("{target_origin}/api/model-jobs/job-1/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(
        sse_resp
            .headers()
            .get("x-model-job-upstream-status")
            .unwrap(),
        "200"
    );
    let sse_text = sse_resp.text().await.unwrap();
    assert_eq!(sse_text, "data: chunk-1\n\ndata: chunk-2\n\n");

    // 10. WebSocket relay on /proxy-stream-jobs/:id/ws works bidirectionally
    let ws_port = url::Url::parse(&target_origin).unwrap().port().unwrap();
    let ws_url = format!("ws://127.0.0.1:{ws_port}/proxy-stream-jobs/job-1/ws?risu-auth=valid-jwt");
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let first = ws_stream.next().await.unwrap().unwrap();
    assert_eq!(first.to_text().unwrap(), "{\"type\":\"job_accepted\"}");

    ws_stream
        .send(TungsteniteMsg::Text("hello".into()))
        .await
        .unwrap();
    let echoed = ws_stream.next().await.unwrap().unwrap();
    assert_eq!(echoed.to_text().unwrap(), "echo:hello");
}

#[tokio::test]
async fn preserves_stable_origin_across_relaunch_and_isolates_cookies_across_backends() {
    let backend_a_addr = spawn_mock_server(build_mock_pocketrisu_backend("session-token-A")).await;
    let backend_b_addr = spawn_mock_server(build_mock_pocketrisu_backend("session-token-B")).await;
    let backend_a_url = format!("http://{backend_a_addr}");
    let backend_b_url = format!("http://{backend_b_addr}");

    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Launch 1 against Backend A
    let mut bridge1 = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_a_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();
    let origin_a_first = bridge1.base_url.clone();

    let session_a_resp = client
        .post(format!("{origin_a_first}/api/session"))
        .header(header::ORIGIN, &origin_a_first)
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(session_a_resp.status(), StatusCode::OK);
    let cookie_a = extract_cookie_pair(
        session_a_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap(),
    );

    // Save Backend A explicitly and shut down Launch 1 (simulate app quit)
    let save_a = client
        .post(format!("{}/__desktop/api/config", bridge1.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge1.desktop_token)
        .header(header::ORIGIN, &bridge1.control_base_url)
        .json(&json!({ "backendUrl": &backend_a_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_a.status(), StatusCode::OK);
    bridge1.shutdown();
    drop(bridge1);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Launch 2 (relaunch without env override — loads saved backend.json)
    let bridge2 = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: None,
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    // Same backend MUST bind the exact same stable origin across relaunches
    assert_eq!(bridge2.base_url, origin_a_first);

    // Persisted Backend A cookie still authenticates Backend A after relaunch
    let asset_a_after_relaunch = client
        .get(format!("{}/api/asset/6173736574", bridge2.base_url))
        .header(header::COOKIE, &cookie_a)
        .send()
        .await
        .unwrap();
    assert_eq!(asset_a_after_relaunch.status(), StatusCode::OK);

    // Switch to Backend B via Setup API on control origin
    let switch_to_b = client
        .post(format!("{}/__desktop/api/config", bridge2.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge2.desktop_token)
        .header(header::ORIGIN, &bridge2.control_base_url)
        .json(&json!({ "backendUrl": &backend_b_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_to_b.status(), StatusCode::OK);
    let switch_b_json: Value = switch_to_b.json().await.unwrap();
    let origin_b = switch_b_json["targetOrigin"].as_str().unwrap().to_string();
    assert_ne!(origin_b, origin_a_first);

    // Simulate WebView2 sending Backend A's host-scoped loopback cookie + an unprefixed cookie to Backend B
    let leak_probe: Value = client
        .get(format!("{origin_b}/api/echo-cookie"))
        .header(header::COOKIE, format!("{cookie_a}; risu-session=raw-leak"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        leak_probe["cookie"], "",
        "Backend B must never receive Backend A or unprefixed cookies"
    );

    let asset_b_unauth = client
        .get(format!("{origin_b}/api/asset/6173736574"))
        .header(header::COOKIE, &cookie_a)
        .send()
        .await
        .unwrap();
    assert_eq!(asset_b_unauth.status(), StatusCode::UNAUTHORIZED);

    // Authenticate on Backend B and verify both cookies coexist cleanly with strict per-backend filtering
    let session_b_resp = client
        .post(format!("{origin_b}/api/session"))
        .header(header::ORIGIN, &origin_b)
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(session_b_resp.status(), StatusCode::OK);
    let cookie_b = extract_cookie_pair(
        session_b_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap(),
    );

    let combined_jar = format!("{cookie_a}; {cookie_b}");
    let echo_b: Value = client
        .get(format!("{origin_b}/api/echo-cookie"))
        .header(header::COOKIE, &combined_jar)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo_b["cookie"], "risu-session=session-token-B");

    // Switching back to Backend A returns its exact original stable origin and forwards ONLY Backend A's cookie
    let switch_back_a = client
        .post(format!("{}/__desktop/api/config", bridge2.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge2.desktop_token)
        .header(header::ORIGIN, &bridge2.control_base_url)
        .json(&json!({ "backendUrl": &backend_a_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_back_a.status(), StatusCode::OK);
    let switch_a_json: Value = switch_back_a.json().await.unwrap();
    assert_eq!(switch_a_json["targetOrigin"], origin_a_first);

    let echo_a: Value = client
        .get(format!("{origin_a_first}/api/echo-cookie"))
        .header(header::COOKIE, &combined_jar)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo_a["cookie"], "risu-session=session-token-A");
}

#[tokio::test]
async fn skips_ports_reserved_by_other_backends_on_preferred_port_collision() {
    let backend_a_url = "http://127.0.0.1:16101".to_string();
    let backend_b_url = "http://127.0.0.1:16102".to_string();

    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    // Deliberately pre-assign Backend B's preferred deterministic port to Backend A
    // (simulating a hash collision across separate launches where port is currently free).
    let preferred_b = deterministic_port_for_backend(&backend_b_url);
    persist_backend_port(config_dir.path(), &backend_a_url, preferred_b).unwrap();

    // Launch for Backend B MUST skip preferred_b even though preferred_b is not bound!
    let mut bridge_b = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_b_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let port_b = bridge_b.addr.port();
    assert_ne!(
        port_b, preferred_b,
        "Backend B must skip port already persisted for Backend A"
    );

    let saved = load_saved_config(config_dir.path()).unwrap();
    assert_eq!(
        saved.backend_ports.get(&backend_a_url).copied(),
        Some(preferred_b)
    );
    assert_eq!(
        saved.backend_ports.get(&backend_b_url).copied(),
        Some(port_b)
    );

    bridge_b.shutdown();
    drop(bridge_b);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Subsequent launch for Backend B MUST keep its own distinct persisted port_b
    let bridge_b_relaunch = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_b_url),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();
    assert_eq!(bridge_b_relaunch.addr.port(), port_b);
}

#[tokio::test]
async fn rejects_occupied_persisted_port_without_silently_replacing_saved_origin() {
    let backend_a_url = "http://127.0.0.1:16103".to_string();
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let mut bridge_first = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_a_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();
    let saved_port = bridge_first.addr.port();
    bridge_first.shutdown();
    drop(bridge_first);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Occupy the saved port with an unrelated listener
    let blocker = TcpListener::bind(("127.0.0.1", saved_port)).await.unwrap();

    let err = match start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_a_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    {
        Ok(_) => panic!("Expected error when persisted origin port is occupied"),
        Err(e) => e,
    };

    assert!(err.contains("already in use"), "Unexpected error: {err}");
    assert!(
        err.contains(&saved_port.to_string()),
        "Error should cite saved port: {err}"
    );

    // Verify saved port mapping was NOT silently replaced
    let saved = load_saved_config(config_dir.path()).unwrap();
    assert_eq!(
        saved.backend_ports.get(&backend_a_url).copied(),
        Some(saved_port)
    );

    drop(blocker);
}

#[tokio::test]
async fn rewrites_subpath_cookies_and_downgrades_samesite_none() {
    let subpath_backend = Router::new()
        .route(
            "/risu/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/risu/api/session",
            post(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(
                        header::SET_COOKIE,
                        "risu-session=subpath-tok; HttpOnly; SameSite=None; Secure; Path=/risu",
                    )
                    .body(Body::from(r#"{"ok":true}"#))
                    .unwrap()
            }),
        )
        .route(
            "/risu/api/echo-cookie",
            get(|headers: HeaderMap| async move {
                let cookie = headers
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                Json(json!({ "cookie": cookie }))
            }),
        );

    let backend_addr = spawn_mock_server(subpath_backend).await;
    let backend_url = format!("http://{backend_addr}/risu");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let session_resp = client
        .post(format!("{}/api/session", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(session_resp.status(), StatusCode::OK);
    let set_cookie = session_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        set_cookie.contains("Path=/"),
        "expected Path=/: {set_cookie}"
    );
    assert!(!set_cookie.contains("Path=/risu"));
    assert!(
        set_cookie.contains("SameSite=Lax"),
        "expected SameSite=Lax downgrade: {set_cookie}"
    );
    assert!(!set_cookie.to_ascii_lowercase().contains("secure"));

    let cookie_pair = extract_cookie_pair(&set_cookie);
    let echo: Value = client
        .get(format!("{}/api/echo-cookie", bridge.base_url))
        .header(header::COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo["cookie"], "risu-session=subpath-tok");
}

#[tokio::test]
async fn surfaces_invalid_env_override_warning_in_desktop_status() {
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some("ftp://invalid-env-backend:6001".to_string()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let status: Value = client
        .get(format!("{}/__desktop/api/status", bridge.control_base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["envOverrideError"]
        .as_str()
        .unwrap_or("")
        .contains("POCKETRISU_BACKEND_URL"));
}

#[tokio::test]
async fn preserves_config_and_active_backend_when_switch_or_reset_conflicts() {
    let backend_a_url = "http://127.0.0.1:16111".to_string();
    let backend_b_url = "http://127.0.0.1:16112".to_string();
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    // Reserve and occupy Backend B's persisted port before starting on Backend A.
    let occupied_b = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let occupied_b_port = occupied_b.local_addr().unwrap().port();
    save_config(config_dir.path(), &backend_a_url).unwrap();
    persist_backend_port(config_dir.path(), &backend_b_url, occupied_b_port).unwrap();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: None,
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let switch_resp = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": &backend_b_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_resp.status(), StatusCode::CONFLICT);
    assert_eq!(bridge.active_backend_url(), backend_a_url);
    assert_eq!(
        load_saved_config(config_dir.path())
            .unwrap()
            .backend_url
            .as_deref(),
        Some(backend_a_url.as_str())
    );

    // Also occupy the default reset target port and verify reset returns 409 without deleting backend_url.
    let default_blocker = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let blocked_default_port = default_blocker.local_addr().unwrap().port();
    persist_backend_port(
        config_dir.path(),
        "http://127.0.0.1:6001",
        blocked_default_port,
    )
    .unwrap();

    let reset_resp = client
        .post(format!("{}/__desktop/api/reset", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(reset_resp.status(), StatusCode::CONFLICT);
    assert_eq!(
        load_saved_config(config_dir.path())
            .unwrap()
            .backend_url
            .as_deref(),
        Some(backend_a_url.as_str())
    );

    drop(occupied_b);
    drop(default_blocker);
}

#[tokio::test]
async fn preserves_websocket_close_code_and_reason() {
    let ws_backend = Router::new().route(
        "/proxy-stream-jobs/{id}/ws",
        get(|ws: WebSocketUpgrade| async move {
            ws.on_upgrade(|mut socket| async move {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: 4001,
                        reason: "job-expired".into(),
                    })))
                    .await;
            })
        }),
    );

    let backend_addr = spawn_mock_server(ws_backend).await;
    let backend_url = format!("http://{backend_addr}");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_url),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let ws_url = format!(
        "ws://127.0.0.1:{}/proxy-stream-jobs/j1/ws",
        bridge.addr.port()
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let msg = ws_stream.next().await.unwrap().unwrap();
    match msg {
        TungsteniteMsg::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4001);
            assert_eq!(frame.reason.as_str(), "job-expired");
        }
        other => panic!("Expected Close frame 4001, got {other:?}"),
    }
}

#[tokio::test]
async fn drops_malformed_set_cookie_and_rewrites_ws_origin_and_addr_file() {
    let seen_ws_headers = Arc::new(std::sync::Mutex::new(None::<(String, String)>));
    let seen_for_route = Arc::clone(&seen_ws_headers);

    let mock_backend = Router::new()
        .route(
            "/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/api/bad-cookie",
            post(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::SET_COOKIE, "malformed-cookie-no-equals; Path=/")
                    .header(header::SET_COOKIE, "=empty-name; Path=/")
                    .header(header::SET_COOKIE, "good=ok; Path=/")
                    .body(Body::from("{}"))
                    .unwrap()
            }),
        )
        .route(
            "/proxy-stream-jobs/{id}/ws",
            get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                let seen = Arc::clone(&seen_for_route);
                async move {
                    let origin = headers
                        .get(header::ORIGIN)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let sess = headers
                        .get("x-session-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    *seen.lock().unwrap() = Some((origin, sess));
                    ws.on_upgrade(|mut socket| async move {
                        let _ = socket.send(Message::Text("ok".into())).await;
                    })
                }
            }),
        );

    let backend_a_addr = spawn_mock_server(mock_backend.clone()).await;
    let backend_b_addr = spawn_mock_server(mock_backend).await;
    let backend_a_url = format!("http://{backend_a_addr}");
    let backend_b_url = format!("http://{backend_b_addr}");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
    let addr_file_dir = tempfile::tempdir().unwrap();
    let addr_file = addr_file_dir.path().join("nested").join("bridge.addr");

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_a_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: Some(addr_file.clone()),
    })
    .await
    .unwrap();

    // addr_file created atomically inside nested parent dir
    assert_eq!(
        fs::read_to_string(&addr_file).unwrap().trim(),
        bridge.base_url
    );

    // Malformed Set-Cookie headers dropped; valid one namespaced
    let client = test_client_builder().build().unwrap();
    let cookie_resp = client
        .post(format!("{}/api/bad-cookie", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .send()
        .await
        .unwrap();
    let set_cookies: Vec<String> = cookie_resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let cookie_salt = load_saved_config(config_dir.path())
        .and_then(|cfg| cfg.cookie_salt)
        .unwrap();
    let prefix = backend_cookie_prefix_with_salt(&cookie_salt, &backend_a_url);
    assert_eq!(set_cookies, vec![format!("{prefix}good=ok; Path=/")]);

    // WS loopback Origin rewritten to backend origin & x-session-id forwarded
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut ws_req = format!(
        "ws://127.0.0.1:{}/proxy-stream-jobs/j2/ws",
        bridge.addr.port()
    )
    .into_client_request()
    .unwrap();
    ws_req
        .headers_mut()
        .insert(header::ORIGIN, bridge.base_url.parse().unwrap());
    ws_req
        .headers_mut()
        .insert("x-session-id", "ws-sess-42".parse().unwrap());
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    let _ = ws_stream.next().await;
    assert_eq!(
        seen_ws_headers.lock().unwrap().as_ref(),
        Some(&(backend_a_url, "ws-sess-42".to_string()))
    );

    // Switching backend updates addr_file atomically too
    let switch_resp = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": &backend_b_url }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_resp.status(), StatusCode::OK);
    let target_origin = switch_resp.json::<Value>().await.unwrap()["targetOrigin"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        fs::read_to_string(&addr_file).unwrap().trim(),
        target_origin
    );
}

#[tokio::test]
async fn subpath_backend_rewrites_redirects_to_relative_bridge_path() {
    let addr_cell = Arc::new(std::sync::OnceLock::<SocketAddr>::new());
    let addr_for_redirect = Arc::clone(&addr_cell);

    let router = Router::new()
        .route(
            "/subpath/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/subpath/api/redirect",
            get(move || {
                let addr_cell = Arc::clone(&addr_for_redirect);
                async move {
                    let addr = addr_cell.get().unwrap();
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(
                            header::LOCATION,
                            format!("http://{addr}/subpath/api/done?ok=1"),
                        )
                        .body(Body::empty())
                        .unwrap()
                }
            }),
        );

    let backend_addr = spawn_mock_server(router).await;
    let _ = addr_cell.set(backend_addr);
    let backend_url = format!("http://{backend_addr}/subpath");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_url),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let redir_resp = client
        .get(format!("{}/api/redirect", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(redir_resp.status(), StatusCode::FOUND);
    assert_eq!(
        redir_resp.headers().get(header::LOCATION).unwrap(),
        "/api/done?ok=1"
    );

    let base_path = bridge
        .base_url
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(_, p)| format!("/{}", p.trim_end_matches('/')))
        .unwrap_or_default();
    let raw_req = format!(
        "GET {base_path}/api/%2e%2e%2fhealthz HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        bridge.addr
    );
    let mut sock = TcpStream::connect(bridge.addr).await.unwrap();
    sock.write_all(raw_req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    sock.read_to_end(&mut buf).await.unwrap();
    assert!(
        String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 400 Bad Request"),
        "expected 400 for encoded subpath escape: {}",
        String::from_utf8_lossy(&buf)
    );
}

#[tokio::test]
async fn negotiates_only_upstream_selected_websocket_subprotocol() {
    let ws_router = Router::new().route(
        "/proxy-stream-jobs/{id}/ws",
        get(|ws: WebSocketUpgrade| async move {
            ws.protocols(["proto-b"])
                .on_upgrade(|mut socket| async move {
                    let _ = socket.send(Message::Text("ok".into())).await;
                })
        }),
    );
    let backend_addr = spawn_mock_server(ws_router).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let ws_url = format!(
        "ws://127.0.0.1:{}/proxy-stream-jobs/job-subproto/ws",
        bridge.addr.port()
    );
    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut().insert(
        "sec-websocket-protocol",
        "proto-a, proto-b".parse().unwrap(),
    );

    let (mut stream, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(
        resp.headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some("proto-b")
    );
    let msg = stream.next().await.unwrap().unwrap();
    assert_eq!(msg.to_text().unwrap(), "ok");
}

#[tokio::test]
async fn rejects_missing_or_mismatched_host_header_on_bridge() {
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some("http://127.0.0.1:16106".to_string()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    for raw_req in [
        "GET /__desktop/api/status HTTP/1.1\r\nConnection: close\r\n\r\n".to_string(),
        "GET /__desktop/api/status HTTP/1.1\r\nHost: 127.0.0.1:9999\r\nConnection: close\r\n\r\n"
            .to_string(),
    ] {
        let mut sock = TcpStream::connect(bridge.control_addr).await.unwrap();
        sock.write_all(raw_req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf);
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for bad Host, got: {resp}"
        );
    }
}

#[tokio::test]
async fn proxies_multiple_concurrent_sse_streams_and_isolates_abort() {
    use tokio::sync::{oneshot, watch, Barrier};

    struct DropNotifier(Option<oneshot::Sender<()>>);
    impl Drop for DropNotifier {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    let barrier = Arc::new(Barrier::new(3));
    let (release_tx, release_rx) = watch::channel(false);
    let (abort_tx, abort_rx) = oneshot::channel::<()>();
    let abort_tx = Arc::new(std::sync::Mutex::new(Some(abort_tx)));

    let sse_router = Router::new().route(
        "/api/model-jobs/{id}/stream",
        get({
            let barrier = Arc::clone(&barrier);
            let release_rx = release_rx.clone();
            let abort_tx = Arc::clone(&abort_tx);
            move |AxumPath(id): AxumPath<String>| {
                let barrier = Arc::clone(&barrier);
                let mut rx = release_rx.clone();
                let abort_tx = Arc::clone(&abort_tx);
                async move {
                    let drop_guard = if id == "s1" {
                        abort_tx
                            .lock()
                            .unwrap()
                            .take()
                            .map(|tx| DropNotifier(Some(tx)))
                    } else {
                        None
                    };
                    let stream = async_stream_body(id, barrier, &mut rx, drop_guard);
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .header("x-model-job-upstream-status", "200")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }
        }),
    );

    fn async_stream_body(
        id: String,
        barrier: Arc<Barrier>,
        rx: &mut watch::Receiver<bool>,
        drop_guard: Option<DropNotifier>,
    ) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send + 'static
    {
        let rx = rx.clone();
        futures_util::stream::unfold(
            Some((0u8, id, barrier, rx, drop_guard)),
            |state| async move {
                let (step, id, barrier, mut rx, drop_guard) = state?;
                match step {
                    0 => {
                        barrier.wait().await;
                        let chunk = axum::body::Bytes::from(format!("data: {id}-part1\n\n"));
                        Some((Ok(chunk), Some((1, id, barrier, rx, drop_guard))))
                    }
                    1 => {
                        if id == "s1" {
                            // Hold open until the client aborts/drops the stream;
                            // dropping this future triggers `drop_guard`.
                            let _hold = drop_guard;
                            std::future::pending::<()>().await;
                            unreachable!()
                        }
                        while !*rx.borrow() {
                            if rx.changed().await.is_err() {
                                return None;
                            }
                        }
                        let chunk = axum::body::Bytes::from(format!("data: {id}-part2\n\n"));
                        Some((Ok(chunk), None))
                    }
                    _ => None,
                }
            },
        )
    }

    let backend_addr = spawn_mock_server(sse_router).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let mut resp1 = client
        .get(format!("{}/api/model-jobs/s1/stream", bridge.base_url))
        .send()
        .await
        .unwrap();
    let mut resp2 = client
        .get(format!("{}/api/model-jobs/s2/stream", bridge.base_url))
        .send()
        .await
        .unwrap();
    let mut resp3 = client
        .get(format!("{}/api/model-jobs/s3/stream", bridge.base_url))
        .send()
        .await
        .unwrap();

    // All three receive chunk 1 simultaneously.
    let c1 = resp1.chunk().await.unwrap().unwrap();
    let c2 = resp2.chunk().await.unwrap().unwrap();
    let c3 = resp3.chunk().await.unwrap().unwrap();
    assert_eq!(c1, "data: s1-part1\n\n");
    assert_eq!(c2, "data: s2-part1\n\n");
    assert_eq!(c3, "data: s3-part1\n\n");

    // Abort only s1 by dropping its HTTP response; upstream must see disconnect.
    drop(resp1);
    tokio::time::timeout(std::time::Duration::from_secs(3), abort_rx)
        .await
        .expect("upstream s1 should observe abort within 3s")
        .unwrap();

    // Release s2 and s3 to finish.
    let _ = release_tx.send(true);
    let body2 = resp2.text().await.unwrap();
    let body3 = resp3.text().await.unwrap();
    assert_eq!(body2, "data: s2-part2\n\n");
    assert_eq!(body3, "data: s3-part2\n\n");
}

#[tokio::test]
async fn proxies_eight_concurrent_model_job_websockets_and_isolates_close() {
    use tokio::sync::Barrier;

    let barrier = Arc::new(Barrier::new(8));
    let ws_router = Router::new()
        .route("/api/patch", post(|| async { Json(json!({ "ok": true })) }))
        .route(
            "/api/model-jobs/{id}/ws",
            get({
                let barrier = Arc::clone(&barrier);
                move |AxumPath(id): AxumPath<String>, ws: WebSocketUpgrade| {
                    let barrier = Arc::clone(&barrier);
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let header_json = json!({
                                "type": "headers",
                                "jobId": id,
                                "status": "running",
                                "upstreamStatus": 200,
                                "contentType": "text/event-stream",
                            })
                            .to_string();
                            let _ = socket.send(Message::Text(header_json.into())).await;
                            barrier.wait().await;
                            let _ = socket
                                .send(Message::Binary(format!("data: {id}-1\n\n").into()))
                                .await;
                            if id == "job-0" {
                                while let Some(Ok(_)) = socket.next().await {}
                                return;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            let _ = socket
                                .send(Message::Binary(format!("data: {id}-2\n\n").into()))
                                .await;
                            let _ = socket
                                .send(Message::Text(r#"{"type":"end","status":"done"}"#.into()))
                                .await;
                            let _ = socket
                                .send(Message::Close(Some(CloseFrame {
                                    code: 1000,
                                    reason: "done".into(),
                                })))
                                .await;
                        })
                    }
                }
            }),
        );

    let backend_addr = spawn_mock_server(ws_router).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    // Connect 8 concurrent WebSocket streams (> HTTP/1.1 6-connection browser cap).
    let mut handles = Vec::new();
    for i in 0..8 {
        let ws_url = format!(
            "ws://127.0.0.1:{}/api/model-jobs/job-{i}/ws?risu-auth=tok",
            bridge.addr.port()
        );
        handles.push(tokio::spawn(async move {
            let (mut stream, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
            let first = stream.next().await.unwrap().unwrap();
            let hdr: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(hdr["type"], "headers");
            assert_eq!(hdr["jobId"], format!("job-{i}"));

            let chunk1 = stream.next().await.unwrap().unwrap();
            let mut bytes = chunk1.into_data().to_vec();
            if i == 0 {
                // Close job-0 early without disturbing jobs 1..7
                let _ = stream.close(None).await;
                return (i, bytes, None);
            }

            let mut end_status = None;
            while let Some(Ok(msg)) = stream.next().await {
                match msg {
                    TungsteniteMsg::Binary(b) => bytes.extend_from_slice(&b),
                    TungsteniteMsg::Text(t) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        if v["type"] == "end" {
                            end_status = v["status"].as_str().map(str::to_string);
                            break;
                        }
                    }
                    TungsteniteMsg::Close(_) => break,
                    _ => {}
                }
            }
            (i, bytes, end_status)
        }));
    }

    // While the 8 WebSockets are running, an HTTP /api/patch through the bridge succeeds promptly.
    let http_client = test_client_builder().build().unwrap();
    let patch_resp = http_client
        .post(format!("{}/api/patch", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .json(&json!({ "ops": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);

    for handle in handles {
        let (i, bytes, end_status) = handle.await.unwrap();
        let text = String::from_utf8(bytes).unwrap();
        if i == 0 {
            assert_eq!(text, "data: job-0-1\n\n");
            assert_eq!(end_status, None);
        } else {
            assert_eq!(text, format!("data: job-{i}-1\n\ndata: job-{i}-2\n\n"));
            assert_eq!(end_status.as_deref(), Some("done"));
        }
    }
}

#[tokio::test]
async fn open_setup_query_redirects_only_for_top_level_navigation() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-open-setup")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Non-navigation fetch must be rejected and must not reveal control_base_url
    let fetch_resp = client
        .get(format!("{}/?open_setup=1", bridge.base_url))
        .header("sec-fetch-mode", "cors")
        .header("sec-fetch-dest", "empty")
        .send()
        .await
        .unwrap();
    assert_eq!(fetch_resp.status(), StatusCode::FORBIDDEN);
    assert!(fetch_resp.headers().get(header::LOCATION).is_none());

    // Top-level document navigation redirects to control origin setup page
    let nav_resp = client
        .get(format!("{}/?open_setup=1", bridge.base_url))
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .send()
        .await
        .unwrap();
    assert_eq!(nav_resp.status(), StatusCode::FOUND);
    assert_eq!(
        nav_resp.headers().get(header::LOCATION).unwrap(),
        &format!("{}/__desktop/setup", bridge.control_base_url)
    );

    // App origin continues returning 404 for /__desktop/*
    let app_setup_resp = client
        .get(format!("{}/__desktop/setup", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(app_setup_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stages_one_time_loopback_downloads_with_origin_and_filename_sanitization() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-dl")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();

    // Missing Origin or cross-origin POST is rejected
    let missing_origin = client
        .post(format!("{}/__client/download", bridge.base_url))
        .body(vec![1u8, 2, 3])
        .send()
        .await
        .unwrap();
    assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);

    let bad_origin = client
        .post(format!("{}/__client/download", bridge.base_url))
        .header(header::ORIGIN, "https://evil.example")
        .body(vec![1u8, 2, 3])
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    // Bad Host header is rejected
    let mut sock = TcpStream::connect(bridge.addr).await.unwrap();
    sock.write_all(
        b"POST /__client/download HTTP/1.1\r\nHost: 127.0.0.1:9999\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
    )
    .await
    .unwrap();
    let mut raw_buf = Vec::new();
    sock.read_to_end(&mut raw_buf).await.unwrap();
    assert!(String::from_utf8_lossy(&raw_buf).starts_with("HTTP/1.1 403 Forbidden"));

    // Valid same-origin stage succeeds and sanitizes filename
    let payload = b"PK\x03\x04charx-bytes".to_vec();
    let stage_resp = client
        .post(format!("{}/__client/download", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .header("sec-fetch-site", "same-origin")
        .header(
            "x-download-filename",
            "../../%EC%BA%90%EB%A6%AD%ED%84%B0:card?.charx",
        )
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(stage_resp.status(), StatusCode::OK);
    let staged: Value = stage_resp.json().await.unwrap();
    assert_eq!(staged["filename"], "캐릭터_card_.charx");
    let dl_path = staged["url"].as_str().unwrap().to_string();
    assert!(dl_path.starts_with("/__client/download/"));

    // GET delivers bytes + RFC 5987 Content-Disposition and consumes the token
    let dl_resp = client
        .get(format!("{}{}", bridge.base_url, dl_path))
        .send()
        .await
        .unwrap();
    assert_eq!(dl_resp.status(), StatusCode::OK);
    let cd = dl_resp
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(cd.contains("attachment;"));
    assert!(cd.contains("filename*=UTF-8''%EC%BA%90%EB%A6%AD%ED%84%B0_card_.charx"));
    assert_eq!(dl_resp.bytes().await.unwrap().as_ref(), payload.as_slice());

    // Second GET returns 404 (one-time consumption)
    let second_resp = client
        .get(format!("{}{}", bridge.base_url, dl_path))
        .send()
        .await
        .unwrap();
    assert_eq!(second_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn supports_android_two_phase_download_probe_then_consume() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-android-dl")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let payload = b"android-backup-bytes".to_vec();
    let stage_resp = client
        .post(format!("{}/__client/download", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .header("sec-fetch-site", "same-origin")
        .header("x-download-filename", "backup.risubackup")
        .body(payload.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(stage_resp.status(), StatusCode::OK);
    let staged: Value = stage_resp.json().await.unwrap();
    let dl_path = staged["url"].as_str().unwrap().to_string();

    // Phase 1: Chromium WebView navigation probe keeps the token once
    let nav_probe_resp = client
        .get(format!("{}{}", bridge.base_url, dl_path))
        .header("sec-fetch-site", "same-origin")
        .header("sec-fetch-mode", "navigate")
        .send()
        .await
        .unwrap();
    assert_eq!(nav_probe_resp.status(), StatusCode::OK);
    assert_eq!(
        nav_probe_resp.bytes().await.unwrap().as_ref(),
        payload.as_slice()
    );

    // Phase 2: Native DownloadListener consumes the staged payload with X-PocketRisu-Consume: 1
    let consume_resp = client
        .get(format!("{}{}", bridge.base_url, dl_path))
        .header("x-pocketrisu-consume", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(consume_resp.status(), StatusCode::OK);
    assert_eq!(
        consume_resp.bytes().await.unwrap().as_ref(),
        payload.as_slice()
    );

    // Subsequent fetch is gone
    let gone_resp = client
        .get(format!("{}{}", bridge.base_url, dl_path))
        .send()
        .await
        .unwrap();
    assert_eq!(gone_resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn isolates_loopback_ports_and_emits_csp_nonce_and_asset_etag() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-iso")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Cross-port (same-site) requests to API, open_setup, and WS upgrade must be rejected.
    let same_site_api = client
        .get(format!("{}/api/test_auth", bridge.base_url))
        .header("sec-fetch-site", "same-site")
        .send()
        .await
        .unwrap();
    assert_eq!(same_site_api.status(), StatusCode::FORBIDDEN);

    let same_site_open_setup = client
        .get(format!("{}/?open_setup=1", bridge.base_url))
        .header("sec-fetch-site", "same-site")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .send()
        .await
        .unwrap();
    assert_eq!(same_site_open_setup.status(), StatusCode::FORBIDDEN);

    let same_site_ws = client
        .get(format!("{}/api/model-jobs/job-1/ws", bridge.base_url))
        .header("sec-fetch-site", "same-site")
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .send()
        .await
        .unwrap();
    assert_eq!(same_site_ws.status(), StatusCode::FORBIDDEN);

    // Top-level same-site navigation to `/` (e.g. from control setup origin) is allowed.
    let same_site_root_nav = client
        .get(format!("{}/?force_app=1", bridge.base_url))
        .header("sec-fetch-site", "same-site")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .send()
        .await
        .unwrap();
    assert_eq!(same_site_root_nav.status(), StatusCode::OK);

    // Static assets support ETag + 304 Not Modified.
    let asset_resp = client
        .get(format!("{}/assets/app.js", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(asset_resp.status(), StatusCode::OK);
    let etag = asset_resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cached_resp = client
        .get(format!("{}/assets/app.js", bridge.base_url))
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(cached_resp.status(), StatusCode::NOT_MODIFIED);

    // Main app HTML emits the baseline anti-framing / base-uri / object CSP.
    let index_resp = client
        .get(format!("{}/", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);
    let app_csp = index_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        app_csp,
        "object-src 'none'; base-uri 'self'; frame-ancestors 'none'"
    );
    assert_eq!(
        index_resp.headers().get(header::X_FRAME_OPTIONS).unwrap(),
        "DENY"
    );

    // Control setup page emits a fresh per-request CSP nonce matching the inline script.
    let setup_resp = client
        .get(format!("{}/__desktop/setup", bridge.control_base_url))
        .header("sec-fetch-site", "same-site")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .send()
        .await
        .unwrap();
    assert_eq!(setup_resp.status(), StatusCode::OK);
    let csp = setup_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("'nonce-"));
    assert!(!csp.contains("script-src 'unsafe-inline'"));
    let body = setup_resp.text().await.unwrap();
    let nonce = csp
        .split("'nonce-")
        .nth(1)
        .and_then(|s| s.split('\'').next())
        .unwrap();
    assert!(body.contains(&format!("<script nonce=\"{nonce}\">")));

    // Control status API rejects cross-port same-site reads.
    let status_same_site = client
        .get(format!("{}/__desktop/api/status", bridge.control_base_url))
        .header("sec-fetch-site", "same-site")
        .send()
        .await
        .unwrap();
    assert_eq!(status_same_site.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn rejects_http_and_ws_subpath_escape_requests_before_contacting_backend() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let outside_hits = Arc::new(AtomicUsize::new(0));
    let outside_http_hits = Arc::clone(&outside_hits);
    let outside_ws_hits = Arc::clone(&outside_hits);

    let router = Router::new()
        .route(
            "/subpath/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/secret",
            get(move || {
                let hits = Arc::clone(&outside_http_hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "outside-secret"
                }
            }),
        )
        .route(
            "/other-ws",
            get(move |ws: WebSocketUpgrade| {
                let hits = Arc::clone(&outside_ws_hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    ws.on_upgrade(|mut socket| async move {
                        let _ = socket.send(Message::Text("leaked".into())).await;
                    })
                }
            }),
        );

    let backend_addr = spawn_mock_server(router).await;
    let backend_url = format!("http://{backend_addr}/subpath");
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(backend_url),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let host = format!("127.0.0.1:{}", bridge.addr.port());
    for raw_path in [
        "/api/../../secret",
        "/api/%2e%2e/%2e%2e/secret",
        "/api/..%2f..%2fsecret",
    ] {
        let raw_req =
            format!("GET {raw_path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        let mut sock = TcpStream::connect(bridge.addr).await.unwrap();
        sock.write_all(raw_req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf);
        assert!(
            resp.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for HTTP subpath escape '{raw_path}', got: {resp}"
        );
    }

    for ws_path in [
        "/proxy-stream-jobs/../../other-ws",
        "/proxy-stream-jobs/%2e%2e/%2e%2e/other-ws",
    ] {
        let raw_ws = format!(
            "GET {ws_path} HTTP/1.1\r\n\
             Host: {host}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade, close\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        let mut sock = TcpStream::connect(bridge.addr).await.unwrap();
        sock.write_all(raw_ws.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf);
        assert!(
            resp.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for WS subpath escape '{ws_path}', got: {resp}"
        );
    }

    assert_eq!(outside_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn hardens_prefix_escape_origin_mutations_canonical_index_delete_framing_redirects_switches_and_disk_downloads() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let outside_hits = Arc::new(AtomicUsize::new(0));
    let delete_had_te = Arc::new(AtomicBool::new(false));
    let outside_hits_route = Arc::clone(&outside_hits);
    let delete_te_route = Arc::clone(&delete_had_te);
    let backend_addr_cell = Arc::new(std::sync::OnceLock::<SocketAddr>::new());
    let backend_addr_redir = Arc::clone(&backend_addr_cell);

    let router = Router::new()
        .route("/api/test_auth", get(|| async { Json(json!({ "status": "success" })) }))
        .route(
            "/healthz",
            get(move || {
                let hits = Arc::clone(&outside_hits_route);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "secret-healthz"
                }
            }),
        )
        .route(
            "/api/item",
            axum::routing::delete(move |headers: HeaderMap| {
                let had_te = Arc::clone(&delete_te_route);
                async move {
                    if headers.contains_key(header::TRANSFER_ENCODING) {
                        had_te.store(true, Ordering::SeqCst);
                    }
                    Json(json!({ "deleted": true }))
                }
            }),
        )
        .route(
            "/api/redirect-upper",
            get(move || {
                let cell = Arc::clone(&backend_addr_redir);
                async move {
                    let addr = cell.get().unwrap();
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(
                            header::LOCATION,
                            format!("HTTP://127.0.0.1:{}/api/done?case=1", addr.port()),
                        )
                        .body(Body::empty())
                        .unwrap()
                }
            }),
        )
        .route(
            "/api/redirect-backslash",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "/\\evil.example/phish")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/api/redirect-js",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "javascript:alert(1)")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/api/echo-headers",
            get(|headers: HeaderMap| async move {
                let mut map = serde_json::Map::new();
                for (k, v) in headers.iter() {
                    if let Ok(s) = v.to_str() {
                        map.insert(k.as_str().to_ascii_lowercase(), json!(s));
                    }
                }
                Json(Value::Object(map))
            }),
        )
        .route(
            "/api/redirect-unspecified",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "http://0.0.0.0/secret")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/api/redirect-mapped",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "http://[::ffff:127.0.0.1]/secret")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/api/redirect-sublocal",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "http://sub.localhost/secret")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/api/redirect-nonutf8",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(
                        header::LOCATION,
                        axum::http::HeaderValue::from_bytes(b"http://127.0.0.1/\xff").unwrap(),
                    )
                    .body(Body::empty())
                    .unwrap()
            }),
        );

    let backend_a_addr = spawn_mock_server(router).await;
    let _ = backend_addr_cell.set(backend_a_addr);
    let backend_b_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-b")).await;
    let backend_c_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-c")).await;

    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
    let addr_file = config_dir.path().join("bridge.addr");

    let mut bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_a_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: Some(addr_file.clone()),
    })
    .await
    .unwrap();

    let host = format!("127.0.0.1:{}", bridge.addr.port());
    for raw_path in [
        "/api/../healthz",
        "/api/%2e%2e/healthz",
        "/api/%2e%2e%2fhealthz",
    ] {
        let raw_req = format!("GET {raw_path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        let mut sock = TcpStream::connect(bridge.addr).await.unwrap();
        sock.write_all(raw_req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        assert!(
            String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for {raw_path}: {}",
            String::from_utf8_lossy(&buf)
        );
    }
    assert_eq!(outside_hits.load(Ordering::SeqCst), 0);

    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // Missing and cross-origin POST on /api/* must return 403
    let missing_origin = client
        .post(format!("{}/api/session", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);
    let evil_origin = client
        .post(format!("{}/api/session", bridge.base_url))
        .header(header::ORIGIN, "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(evil_origin.status(), StatusCode::FORBIDDEN);

    // Canonical root-doc global injection + nosniff
    for index_path in ["//index.html", "/%69ndex.html"] {
        let resp = client
            .get(format!("{}{index_path}", bridge.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        let html = resp.text().await.unwrap();
        assert!(html.contains("globalThis.__POCKETRISU_DESKTOP__ = true;"), "missing globals for {index_path}");
    }

    // Bodyless DELETE must not send Transfer-Encoding: chunked
    let del_resp = client
        .delete(format!("{}/api/item", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    assert!(!delete_had_te.load(Ordering::SeqCst));

    // Redirect hardening: uppercase host rewritten to relative path, /\ sanitized, javascript: stripped
    let redir_upper = client
        .get(format!("{}/api/redirect-upper", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(redir_upper.headers().get(header::LOCATION).unwrap(), "/api/done?case=1");

    let redir_backslash = client
        .get(format!("{}/api/redirect-backslash", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(redir_backslash.headers().get(header::LOCATION).unwrap(), "/evil.example/phish");

    let redir_js = client
        .get(format!("{}/api/redirect-js", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert!(redir_js.headers().get(header::LOCATION).is_none());

    for path in [
        "/api/redirect-unspecified",
        "/api/redirect-mapped",
        "/api/redirect-sublocal",
        "/api/redirect-nonutf8",
    ] {
        let res = client
            .get(format!("{}{path}", bridge.base_url))
            .send()
            .await
            .unwrap();
        assert!(
            res.headers().get(header::LOCATION).is_none(),
            "expected disallowed redirect Location stripped for {path}: {:?}",
            res.headers().get(header::LOCATION)
        );
    }

    // Disk-backed /__client/download removes temp file after consume
    let staged_res = client
        .post(format!("{}/__client/download", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .header("x-download-filename", "disk-test.bin")
        .body(vec![42u8; 4096])
        .send()
        .await
        .unwrap();
    assert_eq!(staged_res.status(), StatusCode::OK);
    let staged_json: Value = staged_res.json().await.unwrap();
    let staged_url = staged_json["url"].as_str().unwrap();
    let staged_dir = config_dir.path().join(".staged-downloads");
    let staged_entries: Vec<_> = fs::read_dir(&staged_dir)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(staged_entries.len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&staged_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "staged download dir must be 0700, got {dir_mode:o}");
        let file_mode = fs::metadata(staged_entries[0].path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "staged download file must be 0600, got {file_mode:o}");
    }
    let fetched = client
        .get(format!("{}{}", bridge.base_url, staged_url))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), StatusCode::OK);
    assert_eq!(fetched.bytes().await.unwrap().len(), 4096);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(fs::read_dir(&staged_dir).unwrap().count(), 0);

    // Bridge must never leak x-desktop-token to upstream backends.
    let echo_headers_res: Value = client
        .get(format!("{}/api/echo-headers", bridge.base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        echo_headers_res.get(DESKTOP_TOKEN_HEADER).is_none(),
        "x-desktop-token must be stripped before forwarding to upstream: {echo_headers_res}"
    );

    // Concurrent switches must leave active_base_url, status targetOrigin, and addr_file consistent
    let sw1 = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": format!("http://{backend_b_addr}") }))
        .send();
    let sw2 = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": format!("http://{backend_c_addr}") }))
        .send();
    let (r1, r2) = tokio::join!(sw1, sw2);
    assert_eq!(r1.unwrap().status(), StatusCode::OK);
    assert_eq!(r2.unwrap().status(), StatusCode::OK);
    let status: Value = client
        .get(format!("{}/__desktop/api/status", bridge.control_base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["targetOrigin"].as_str().unwrap(), bridge.active_base_url());
    assert_eq!(fs::read_to_string(&addr_file).unwrap().trim(), bridge.active_base_url());

    bridge.shutdown();
}

#[tokio::test]
async fn strips_tab_obfuscated_and_subpath_tab_redirect_locations() {
    let root_router = Router::new()
        .route(
            "/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/api/redirect-tab-loopback",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(
                        header::LOCATION,
                        axum::http::HeaderValue::from_static("/\t/127.0.0.1:9999/steal"),
                    )
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/api/redirect-tab-backslash",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(
                        header::LOCATION,
                        axum::http::HeaderValue::from_static("/\t\\evil.example/phish"),
                    )
                    .body(Body::empty())
                    .unwrap()
            }),
        );

    let subpath_router = Router::new()
        .route(
            "/subpath/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/subpath/api/redirect-subpath-tab",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(
                        header::LOCATION,
                        axum::http::HeaderValue::from_static("/subpath/\t/127.0.0.1:9999/steal"),
                    )
                    .body(Body::empty())
                    .unwrap()
            }),
        );

    let root_addr = spawn_mock_server(root_router).await;
    let subpath_addr = spawn_mock_server(subpath_router).await;
    let dist_dir = create_temp_dist();
    let client = test_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let cfg_root = tempfile::tempdir().unwrap();
    let mut bridge_root = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: cfg_root.path().to_path_buf(),
        env_backend_url: Some(format!("http://{root_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    for path in ["/api/redirect-tab-loopback", "/api/redirect-tab-backslash"] {
        let resp = client
            .get(format!("{}{path}", bridge_root.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert!(
            resp.headers().get(header::LOCATION).is_none(),
            "expected tab-obfuscated Location stripped for {path}: {:?}",
            resp.headers().get(header::LOCATION)
        );
    }
    bridge_root.shutdown();

    let cfg_sub = tempfile::tempdir().unwrap();
    let mut bridge_sub = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: cfg_sub.path().to_path_buf(),
        env_backend_url: Some(format!("http://{subpath_addr}/subpath")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let sub_resp = client
        .get(format!("{}/api/redirect-subpath-tab", bridge_sub.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(sub_resp.status(), StatusCode::FOUND);
    assert!(
        sub_resp.headers().get(header::LOCATION).is_none(),
        "expected subpath tab-obfuscated Location stripped: {:?}",
        sub_resp.headers().get(header::LOCATION)
    );
    bridge_sub.shutdown();
}

#[tokio::test]
async fn rejects_self_proxy_loops_and_attaches_hop_header() {
    let seen_http_hop = Arc::new(std::sync::Mutex::new(None::<String>));
    let seen_ws_hop = Arc::new(std::sync::Mutex::new(None::<String>));
    let http_hop_capture = Arc::clone(&seen_http_hop);
    let ws_hop_capture = Arc::clone(&seen_ws_hop);

    let router = Router::new()
        .route(
            "/api/test_auth",
            get(move |headers: HeaderMap| {
                let cap = Arc::clone(&http_hop_capture);
                async move {
                    let val = headers
                        .get(BRIDGE_HOP_HEADER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *cap.lock().unwrap() = val;
                    Json(json!({ "status": "success" }))
                }
            }),
        )
        .route(
            "/proxy-stream-jobs/{id}/ws",
            get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                let cap = Arc::clone(&ws_hop_capture);
                async move {
                    let val = headers
                        .get(BRIDGE_HOP_HEADER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *cap.lock().unwrap() = val;
                    ws.on_upgrade(|mut socket| async move {
                        let _ = socket.send(Message::Text("ok".into())).await;
                    })
                }
            }),
        );

    let backend_addr = spawn_mock_server(router).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let mut bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();

    // Normal outbound HTTP & WS proxy requests attach x-pocketrisu-bridge-hop: 1
    let ok_resp = client
        .get(format!("{}/api/test_auth", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(seen_http_hop.lock().unwrap().as_deref(), Some("1"));

    let ws_req = format!("ws://127.0.0.1:{}/proxy-stream-jobs/j1/ws", bridge.addr.port())
        .into_client_request()
        .unwrap();
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    let _ = ws_stream.next().await;
    assert_eq!(seen_ws_hop.lock().unwrap().as_deref(), Some("1"));

    // Incoming HTTP request carrying x-pocketrisu-bridge-hop: 1 returns 508 Loop Detected
    let hop_http_resp = client
        .get(format!("{}/api/test_auth", bridge.base_url))
        .header(BRIDGE_HOP_HEADER, "1")
        .send()
        .await
        .unwrap();
    assert_eq!(hop_http_resp.status(), StatusCode::LOOP_DETECTED);

    // Incoming WS upgrade carrying x-pocketrisu-bridge-hop: 1 returns 508 Loop Detected
    let mut hop_ws_req = format!("ws://127.0.0.1:{}/proxy-stream-jobs/j1/ws", bridge.addr.port())
        .into_client_request()
        .unwrap();
    hop_ws_req
        .headers_mut()
        .insert(BRIDGE_HOP_HEADER, "1".parse().unwrap());
    let ws_err = tokio_tungstenite::connect_async(hop_ws_req)
        .await
        .unwrap_err();
    match ws_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status().as_u16(), 508);
        }
        other => panic!("expected HTTP 508 rejection for WS hop header, got {other:?}"),
    }

    // Switching backend target to bridge's own control port rejects proxy attempts with 508 Loop Detected
    let ctrl_port = bridge.control_addr.port();
    let switch_resp = client
        .post(format!("{}/__desktop/api/config", bridge.control_base_url))
        .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
        .header(header::ORIGIN, &bridge.control_base_url)
        .json(&json!({ "backendUrl": format!("http://localhost:{ctrl_port}") }))
        .send()
        .await
        .unwrap();
    assert_eq!(switch_resp.status(), StatusCode::OK);
    let self_target_origin = switch_resp.json::<Value>().await.unwrap()["targetOrigin"]
        .as_str()
        .unwrap()
        .to_string();

    let self_http = client
        .get(format!("{self_target_origin}/api/test_auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(self_http.status(), StatusCode::LOOP_DETECTED);

    let self_ws_url = format!(
        "ws://{}/proxy-stream-jobs/j1/ws",
        self_target_origin.trim_start_matches("http://")
    );
    let self_ws_err = tokio_tungstenite::connect_async(self_ws_url)
        .await
        .unwrap_err();
    match self_ws_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status().as_u16(), 508);
        }
        other => panic!("expected HTTP 508 rejection for self-targeted WS, got {other:?}"),
    }

    bridge.shutdown();
}

#[tokio::test]
async fn canonical_dot_and_uppercase_index_paths_inject_desktop_globals_with_no_store() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-index")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let mut bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    // Use raw TCP so Url::parse does not collapse `/./` before sending over the wire.
    let host = format!("127.0.0.1:{}", bridge.addr.port());
    for raw_path in ["/./index.html", "/INDEX.HTML"] {
        let raw_req =
            format!("GET {raw_path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        let mut sock = TcpStream::connect(bridge.addr).await.unwrap();
        sock.write_all(raw_req.as_bytes()).await.unwrap();
        let mut raw_resp = Vec::new();
        sock.read_to_end(&mut raw_resp).await.unwrap();
        let text = String::from_utf8_lossy(&raw_resp);
        let (head, body) = text
            .split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("invalid HTTP response for {raw_path}: {text}"));
        assert!(
            head.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK for {raw_path}, got:\n{head}"
        );
        assert!(
            head.to_ascii_lowercase().contains("cache-control: no-store"),
            "missing Cache-Control: no-store for {raw_path}:\n{head}"
        );
        assert!(
            body.contains("globalThis.__POCKETRISU_DESKTOP__ = true;"),
            "missing desktop globals injection for {raw_path}:\n{body}"
        );
    }

    bridge.shutdown();
}

#[tokio::test]
async fn distinct_installations_derive_different_persisted_salted_cookie_prefixes() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-salt")).await;
    let backend_url = format!("http://{backend_addr}");
    let dist_dir = create_temp_dist();
    let config_dir_1 = tempfile::tempdir().unwrap();
    let config_dir_2 = tempfile::tempdir().unwrap();

    let mut bridge_1 = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir_1.path().to_path_buf(),
        env_backend_url: Some(backend_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let mut bridge_2 = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir_2.path().to_path_buf(),
        env_backend_url: Some(backend_url.clone()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let resp_1 = client
        .post(format!("{}/api/session", bridge_1.base_url))
        .header(header::ORIGIN, &bridge_1.base_url)
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(resp_1.status(), StatusCode::OK);
    let pair_1 = extract_cookie_pair(
        resp_1
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap(),
    );
    let prefix_1 = pair_1.strip_suffix("risu-session=sess-salt").unwrap().to_string();

    let resp_2 = client
        .post(format!("{}/api/session", bridge_2.base_url))
        .header(header::ORIGIN, &bridge_2.base_url)
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(resp_2.status(), StatusCode::OK);
    let pair_2 = extract_cookie_pair(
        resp_2
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap(),
    );
    let prefix_2 = pair_2.strip_suffix("risu-session=sess-salt").unwrap().to_string();

    assert!(prefix_1.starts_with("__pr_") && prefix_1.ends_with('_'));
    assert!(prefix_2.starts_with("__pr_") && prefix_2.ends_with('_'));
    assert_ne!(prefix_1, prefix_2);
    assert_ne!(prefix_1, backend_cookie_prefix(&backend_url));
    assert_ne!(prefix_2, backend_cookie_prefix(&backend_url));

    // Installation 1 cookie must be rejected by Installation 2 bridge
    let cross_install_resp = client
        .get(format!("{}/api/asset/00", bridge_2.base_url))
        .header(header::COOKIE, &pair_1)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_install_resp.status(), StatusCode::UNAUTHORIZED);

    // Restart Installation 1 and verify the exact same salt & cookie prefix persist
    bridge_1.shutdown();
    drop(bridge_1);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut bridge_1_restarted = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir_1.path().to_path_buf(),
        env_backend_url: Some(backend_url),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let resp_1_restarted = client
        .post(format!("{}/api/session", bridge_1_restarted.base_url))
        .header(header::ORIGIN, &bridge_1_restarted.base_url)
        .header("risu-auth", "valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(resp_1_restarted.status(), StatusCode::OK);
    let pair_1_restarted = extract_cookie_pair(
        resp_1_restarted
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap(),
    );
    assert_eq!(pair_1_restarted, pair_1);

    // Previously issued cookie still authenticates after restart
    let auth_after_restart = client
        .get(format!("{}/api/asset/00", bridge_1_restarted.base_url))
        .header(header::COOKIE, &pair_1)
        .send()
        .await
        .unwrap();
    assert_eq!(auth_after_restart.status(), StatusCode::OK);

    bridge_1_restarted.shutdown();
    bridge_2.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn sets_restrictive_unix_permissions_on_staged_download_dir_and_files() {
    use std::os::unix::fs::PermissionsExt;

    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-perm")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let mut bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let stage_resp = client
        .post(format!("{}/__client/download", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .header("sec-fetch-site", "same-origin")
        .header("x-download-filename", "secret-export.risubackup")
        .body(b"sensitive-backup-payload".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(stage_resp.status(), StatusCode::OK);
    let staged: Value = stage_resp.json().await.unwrap();
    let dl_path = staged["url"].as_str().unwrap();

    let staged_dir = config_dir.path().join(".staged-downloads");
    assert_eq!(
        fs::metadata(&staged_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let entries: Vec<_> = fs::read_dir(&staged_dir)
        .unwrap()
        .map(|res| res.unwrap())
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );

    let fetch_resp = client
        .get(format!("{}{dl_path}", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(fetch_resp.status(), StatusCode::OK);
    assert_eq!(
        fetch_resp.bytes().await.unwrap().as_ref(),
        b"sensitive-backup-payload"
    );

    bridge.shutdown();
}

#[tokio::test]
async fn chunked_response_cancellation_aborts_stream_without_clean_eof() {
    let chunk_sent = Arc::new(tokio::sync::Notify::new());
    let chunk_sent_route = Arc::clone(&chunk_sent);
    let hold_open = Arc::new(tokio::sync::Notify::new());
    let hold_open_route = Arc::clone(&hold_open);

    let router = Router::new()
        .route(
            "/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/api/slow-stream",
            get(move || {
                let sent = Arc::clone(&chunk_sent_route);
                let hold = Arc::clone(&hold_open_route);
                async move {
                    let stream = futures_util::stream::unfold(0u8, move |step| {
                        let sent = Arc::clone(&sent);
                        let hold = Arc::clone(&hold);
                        async move {
                            match step {
                                0 => {
                                    sent.notify_one();
                                    Some((
                                        Ok::<_, std::io::Error>(axum::body::Bytes::from(
                                            "data: first-chunk\n\n",
                                        )),
                                        1,
                                    ))
                                }
                                _ => {
                                    hold.notified().await;
                                    None
                                }
                            }
                        }
                    });
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        );

    let backend_addr = spawn_mock_server(router).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let mut bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let mut resp = client
        .get(format!("{}/api/slow-stream", bridge.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let first_chunk = tokio::time::timeout(std::time::Duration::from_secs(3), resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first_chunk.as_ref(), b"data: first-chunk\n\n");

    // Trigger listener cancellation while the upstream chunked stream is still open
    bridge.shutdown();

    let next_res = tokio::time::timeout(std::time::Duration::from_secs(3), resp.chunk())
        .await
        .expect("cancelled stream must fail promptly rather than hang");
    assert!(
        next_res.is_err(),
        "expected connection/incomplete-body error on cancelled chunked response, got: {next_res:?}"
    );

    hold_open.notify_waiters();
}

#[tokio::test]
async fn websocket_proxy_forwards_ping_and_pong_end_to_end() {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<(bool, bool)>();
    let done_tx = Arc::new(std::sync::Mutex::new(Some(done_tx)));
    let done_tx_route = Arc::clone(&done_tx);

    let router = Router::new()
        .route(
            "/api/test_auth",
            get(|| async { Json(json!({ "status": "success" })) }),
        )
        .route(
            "/api/hb-ws",
            get(move |ws: WebSocketUpgrade| {
                let done_tx_route = Arc::clone(&done_tx_route);
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        socket
                            .send(Message::Ping(b"hb-1".to_vec().into()))
                            .await
                            .unwrap();
                        let got_hb_pong =
                            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                                while let Some(Ok(msg)) = socket.recv().await {
                                    if let Message::Pong(payload) = msg {
                                        if payload.as_ref() == b"hb-1" {
                                            return true;
                                        }
                                    }
                                }
                                false
                            })
                            .await
                            .unwrap_or(false);
                        socket
                            .send(Message::Text("alive-after-pong".into()))
                            .await
                            .unwrap();
                        socket
                            .send(Message::Pong(b"u2c-pong".to_vec().into()))
                            .await
                            .unwrap();
                        let got_c2u_pong =
                            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                                while let Some(Ok(msg)) = socket.recv().await {
                                    if let Message::Pong(payload) = msg {
                                        if payload.as_ref() == b"c2u-pong" {
                                            return true;
                                        }
                                    }
                                }
                                false
                            })
                            .await
                            .unwrap_or(false);
                        if let Some(tx) = done_tx_route.lock().unwrap().take() {
                            let _ = tx.send((got_hb_pong, got_c2u_pong));
                        }
                        let _ = socket.close().await;
                    })
                }
            }),
        );

    let backend_addr = spawn_mock_server(router).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let mut bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.19.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let ws_url = format!(
        "{}/api/hb-ws",
        bridge.base_url.replacen("http://", "ws://", 1)
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    let mut saw_ping = false;
    let mut saw_alive = false;
    let mut saw_u2c_pong = false;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(Ok(msg)) = ws_stream.next().await {
            match msg {
                TungsteniteMsg::Ping(payload) if payload.as_ref() == b"hb-1" => {
                    saw_ping = true;
                    ws_stream
                        .send(TungsteniteMsg::Pong(payload))
                        .await
                        .unwrap();
                }
                TungsteniteMsg::Text(text) if text.as_str() == "alive-after-pong" => {
                    saw_alive = true;
                }
                TungsteniteMsg::Pong(payload) if payload.as_ref() == b"u2c-pong" => {
                    saw_u2c_pong = true;
                    ws_stream
                        .send(TungsteniteMsg::Pong(b"c2u-pong".to_vec().into()))
                        .await
                        .unwrap();
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("WS ping/pong exchange timed out");

    let (got_hb_pong, got_c2u_pong) = tokio::time::timeout(std::time::Duration::from_secs(4), done_rx)
        .await
        .expect("server pong verification timed out")
        .expect("server task dropped result channel");

    assert!(saw_ping, "client must receive Ping(hb-1)");
    assert!(got_hb_pong, "upstream must receive Pong(hb-1) forwarded from client");
    assert!(saw_alive, "client must receive alive-after-pong");
    assert!(saw_u2c_pong, "client must receive unsolicited Pong(u2c-pong)");
    assert!(got_c2u_pong, "upstream must receive unsolicited Pong(c2u-pong) forwarded from client");

    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ws_stream.close(None)).await;
    bridge.shutdown();
}

#[tokio::test]
async fn rejects_cross_origin_websocket_upgrades() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-ws-origin")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    for bad_origin in ["https://evil.example", "http://127.0.0.1:9999"] {
        let resp = client
            .get(format!("{}/api/model-jobs/job-1/ws", bridge.base_url))
            .header(header::ORIGIN, bad_origin)
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("sec-websocket-version", "13")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for WS origin {bad_origin}"
        );
    }
}

#[tokio::test]
async fn bounds_staged_download_filename_length() {
    let backend_addr = spawn_mock_server(build_mock_pocketrisu_backend("sess-dl-len")).await;
    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();

    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some(format!("http://{backend_addr}")),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let client = test_client_builder().build().unwrap();
    let long_name = format!("{}.risubackup", "x".repeat(320));
    let stage_resp = client
        .post(format!("{}/__client/download", bridge.base_url))
        .header(header::ORIGIN, &bridge.base_url)
        .header("sec-fetch-site", "same-origin")
        .header("x-download-filename", long_name)
        .body(vec![1u8, 2, 3])
        .send()
        .await
        .unwrap();
    assert_eq!(stage_resp.status(), StatusCode::OK);
    let staged: Value = stage_resp.json().await.unwrap();
    let filename = staged["filename"].as_str().unwrap();
    assert!(filename.ends_with(".risubackup"));
    assert!(filename.len() <= 180);
}

#[tokio::test]
async fn desktop_probe_rejects_oversized_and_redirecting_backends() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let config_dir = tempfile::tempdir().unwrap();
    let dist_dir = create_temp_dist();
    let bridge = start_bridge(BridgeOptions {
        fixed_port: None,
        config_dir: config_dir.path().to_path_buf(),
        env_backend_url: Some("http://127.0.0.1:16199".to_string()),
        asset_source: AssetSource::Directory(dist_dir.path().to_path_buf()),
        app_version: "1.18.0-test".to_string(),
        addr_file: None,
    })
    .await
    .unwrap();

    let huge_body = format!("{{\"status\":\"success\",\"pad\":\"{}\"}}", "a".repeat(80 * 1024));
    let oversized_addr = spawn_mock_server(Router::new().route(
        "/api/test_auth",
        get(move || {
            let body = huge_body.clone();
            async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap()
            }
        }),
    ))
    .await;

    let target_hits = Arc::new(AtomicUsize::new(0));
    let target_hits_clone = Arc::clone(&target_hits);
    let target_addr = spawn_mock_server(Router::new().route(
        "/api/test_auth",
        get(move || {
            let hits = Arc::clone(&target_hits_clone);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Json(json!({ "status": "success" }))
            }
        }),
    ))
    .await;

    let redirect_addr = spawn_mock_server(Router::new().route(
        "/api/test_auth",
        get(move || async move {
            Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, format!("http://{target_addr}/api/test_auth"))
                .body(Body::empty())
                .unwrap()
        }),
    ))
    .await;

    let client = test_client_builder().build().unwrap();
    for probe_url in [format!("http://{oversized_addr}"), format!("http://{redirect_addr}")] {
        let resp = client
            .post(format!("{}/__desktop/api/probe", bridge.control_base_url))
            .header(DESKTOP_TOKEN_HEADER, &bridge.desktop_token)
            .header(header::ORIGIN, &bridge.control_base_url)
            .json(&json!({ "backendUrl": probe_url }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["probe"]["kind"], "incompatible");
    }
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
}
