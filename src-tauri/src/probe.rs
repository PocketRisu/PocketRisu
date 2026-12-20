use crate::config::ENV_BACKEND_CA_CERT;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_PROBE_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeOutcome {
    Compatible {
        #[serde(rename = "authStatus")]
        auth_status: String,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
    LimitedRustBackend {
        #[serde(rename = "statusCode")]
        status_code: u16,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
    Incompatible {
        #[serde(rename = "statusCode")]
        status_code: u16,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
    Unreachable {
        reason: String,
        #[serde(rename = "latencyMs")]
        latency_ms: u64,
        detail: String,
    },
}

impl ProbeOutcome {
    pub fn is_compatible(&self) -> bool {
        matches!(self, ProbeOutcome::Compatible { .. })
    }
}

#[derive(Debug, Deserialize)]
struct TestAuthPayload {
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HealthzPayload {
    status: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CustomCaBundle {
    pub pem: Vec<u8>,
    pub reqwest_certs: Vec<reqwest::Certificate>,
}

pub fn load_custom_ca_bundle(path: &Path) -> Result<CustomCaBundle, String> {
    let pem = std::fs::read(path).map_err(|err| {
        format!(
            "Failed to read custom CA certificate '{}': {err}",
            path.display()
        )
    })?;
    let reqwest_certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|err| {
        format!(
            "Failed to parse PEM CA certificate '{}': {err}",
            path.display()
        )
    })?;
    if reqwest_certs.is_empty() {
        return Err(format!(
            "Failed to parse PEM CA certificate '{}': no PEM certificates found",
            path.display()
        ));
    }
    #[cfg(not(windows))]
    {
        use rustls_pki_types::pem::PemObject;
        use rustls_pki_types::CertificateDer;

        let mut root_store = rustls::RootCertStore::empty();
        let mut parsed_count = 0usize;
        for item in CertificateDer::pem_slice_iter(&pem) {
            let cert = item.map_err(|err| {
                format!(
                    "Failed to parse PEM CA certificate '{}': {err}",
                    path.display()
                )
            })?;
            root_store.add(cert).map_err(|err| {
                format!(
                    "Failed to parse PEM CA certificate '{}': {err}",
                    path.display()
                )
            })?;
            parsed_count += 1;
        }
        if parsed_count == 0 {
            return Err(format!(
                "Failed to parse PEM CA certificate '{}': no PEM certificates found",
                path.display()
            ));
        }
    }
    #[cfg(windows)]
    {
        let pem_str = std::str::from_utf8(&pem).map_err(|err| {
            format!(
                "Failed to parse PEM CA certificate '{}': {err}",
                path.display()
            )
        })?;
        let mut parsed_count = 0usize;
        for (begin_marker, end_marker) in [
            ("-----BEGIN CERTIFICATE-----", "-----END CERTIFICATE-----"),
            ("-----BEGIN TRUSTED CERTIFICATE-----", "-----END TRUSTED CERTIFICATE-----"),
            ("-----BEGIN X509 CERTIFICATE-----", "-----END X509 CERTIFICATE-----"),
        ] {
            let mut cursor = 0usize;
            while let Some(begin_rel) = pem_str[cursor..].find(begin_marker) {
                let begin_idx = cursor + begin_rel;
                let Some(end_rel) = pem_str[begin_idx..].find(end_marker) else {
                    return Err(format!(
                        "Failed to parse PEM CA certificate '{}': truncated certificate block",
                        path.display()
                    ));
                };
                let end_idx = begin_idx + end_rel + end_marker.len();
                native_tls::Certificate::from_pem(&pem_str.as_bytes()[begin_idx..end_idx]).map_err(|err| {
                    format!(
                        "Failed to parse PEM CA certificate '{}': {err}",
                        path.display()
                    )
                })?;
                parsed_count += 1;
                cursor = end_idx;
            }
        }
        if parsed_count == 0 {
            return Err(format!(
                "Failed to parse PEM CA certificate '{}': no PEM certificates found",
                path.display()
            ));
        }
    }
    Ok(CustomCaBundle { pem, reqwest_certs })
}

/// Builds the rustls client config shared by HTTP and WebSocket upstream connections:
/// ring crypto, bundled webpki roots, OS-native roots on desktop (not Android), plus any
/// custom CA certificates from `ca_pem`.
#[cfg(not(windows))]
pub fn build_rustls_client_config(ca_pem: Option<&[u8]>) -> Result<rustls::ClientConfig, String> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::CertificateDer;

    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[cfg(not(target_os = "android"))]
    {
        let native = rustls_native_certs::load_native_certs();
        if !native.certs.is_empty() {
            root_store.add_parsable_certificates(native.certs);
        }
    }
    if let Some(pem_bytes) = ca_pem {
        let mut parsed_count = 0usize;
        for item in CertificateDer::pem_slice_iter(pem_bytes) {
            let cert = item.map_err(|err| format!("Failed to parse custom CA certificate: {err}"))?;
            root_store
                .add(cert)
                .map_err(|err| format!("Failed to add custom CA certificate: {err}"))?;
            parsed_count += 1;
        }
        if parsed_count == 0 {
            return Err("No PEM certificates found in custom CA bundle".to_string());
        }
    }
    // rustls 0.23.48 deprecated `ring::default_provider()` in favor of `aws-lc-rs`,
    // but src-tauri stays on `ring` alongside reqwest 0.13 / tokio-tungstenite 0.30
    // and Android cross-compilation builds.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    Ok(
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|err| format!("Failed to configure TLS protocol versions: {err}"))?
            .with_root_certificates(root_store)
            .with_no_client_auth(),
    )
}

/// Applies the platform TLS trust policy (and optional custom CA bundle) to a reqwest client.
///
/// Windows uses native-tls with the OS store. Other targets hand reqwest a preconfigured
/// rustls config so reqwest 0.13 never falls back to `rustls-platform-verifier` (which needs
/// JNI initialisation on Android and rejects extra roots there) or to an aws-lc-rs provider.
pub fn configure_client_tls(
    builder: reqwest::ClientBuilder,
    ca_bundle: Option<&CustomCaBundle>,
) -> Result<reqwest::ClientBuilder, String> {
    #[cfg(windows)]
    {
        Ok(match ca_bundle {
            Some(bundle) => builder.tls_certs_merge(bundle.reqwest_certs.iter().cloned()),
            None => builder,
        })
    }
    #[cfg(not(windows))]
    {
        let mut config = build_rustls_client_config(ca_bundle.map(|b| b.pem.as_slice()))?;
        // reqwest is built without HTTP/2, so advertise only HTTP/1.1 like reqwest 0.12 did.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(builder.tls_backend_preconfigured(config))
    }
}

pub fn load_custom_ca_certs(path: &Path) -> Result<Vec<reqwest::Certificate>, String> {
    Ok(load_custom_ca_bundle(path)?.reqwest_certs)
}

pub fn load_custom_ca_cert(path: &Path) -> Result<reqwest::Certificate, String> {
    let mut certs = load_custom_ca_certs(path)?;
    Ok(certs.remove(0))
}

pub fn load_custom_ca_bundle_from_env() -> Result<Option<CustomCaBundle>, String> {
    let Ok(raw) = std::env::var(ENV_BACKEND_CA_CERT) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    load_custom_ca_bundle(Path::new(trimmed)).map(Some)
}

pub fn load_custom_ca_cert_from_env() -> Result<Option<reqwest::Certificate>, String> {
    Ok(load_custom_ca_bundle_from_env()?.map(|mut bundle| bundle.reqwest_certs.remove(0)))
}

pub fn build_probe_client_with_ca_bundle(
    timeout: Duration,
    ca_bundle: Option<&CustomCaBundle>,
) -> Result<reqwest::Client, String> {
    let builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(timeout)
        .tcp_nodelay(true)
        .redirect(reqwest::redirect::Policy::none());
    configure_client_tls(builder, ca_bundle)
        .and_then(|builder| builder.build().map_err(|err| err.to_string()))
        .map_err(|err| format!("Failed to construct HTTP probe client: {err}"))
}

pub fn build_probe_client(timeout: Duration) -> Result<reqwest::Client, String> {
    let bundle = load_custom_ca_bundle_from_env()?;
    build_probe_client_with_ca_bundle(timeout, bundle.as_ref())
}

async fn read_bounded_json<T: DeserializeOwned>(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<T, ()> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(());
    }
    let mut buf = Vec::with_capacity(
        response
            .content_length()
            .unwrap_or(0)
            .min(max_bytes as u64) as usize,
    );
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(());
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| ())
}

pub async fn probe_backend(client: &reqwest::Client, base_url: &str) -> ProbeOutcome {
    let base = base_url.trim_end_matches('/');
    let auth_url = format!("{base}/api/test_auth");
    let started = Instant::now();

    let response = match client.get(&auth_url).send().await {
        Ok(resp) => resp,
        Err(err) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let (reason, detail) = classify_reqwest_error(&err, base);
            return ProbeOutcome::Unreachable {
                reason,
                latency_ms,
                detail,
            };
        }
    };

    let status = response.status();
    let status_code = status.as_u16();
    let latency_ms = started.elapsed().as_millis() as u64;

    if status.is_success() {
        match read_bounded_json::<TestAuthPayload>(response, MAX_PROBE_RESPONSE_BYTES).await {
            Ok(payload) => {
                if let Some(auth_status) = payload.status {
                    if matches!(auth_status.as_str(), "unset" | "incorrect" | "success") {
                        let detail = match auth_status.as_str() {
                            "unset" => "Connected to PocketRisu backend (first-time password setup required).".to_string(),
                            "incorrect" => "Connected to PocketRisu backend (password login required).".to_string(),
                            _ => "Connected to PocketRisu backend.".to_string(),
                        };
                        return ProbeOutcome::Compatible {
                            auth_status,
                            latency_ms,
                            detail,
                        };
                    }
                }
                return ProbeOutcome::Incompatible {
                    status_code,
                    latency_ms,
                    detail: format!(
                        "Endpoint {auth_url} returned HTTP {status_code}, but the JSON payload did not match PocketRisu's auth handshake."
                    ),
                };
            }
            Err(_) => {
                return ProbeOutcome::Incompatible {
                    status_code,
                    latency_ms,
                    detail: format!(
                        "Endpoint {auth_url} returned HTTP {status_code}, but the body was not valid PocketRisu JSON."
                    ),
                };
            }
        }
    }

    if status_code == 404 {
        // Kept for backwards compatibility with legacy prototype pocketrisu-server
        // binaries, which exposed only /healthz + static dist and 404'd every
        // /api/* route; current builds implement the full PocketRisu API.
        let healthz_url = format!("{base}/healthz");
        if let Ok(health_resp) = client.get(&healthz_url).send().await {
            if health_resp.status().is_success() {
                if let Ok(health) =
                    read_bounded_json::<HealthzPayload>(health_resp, MAX_PROBE_RESPONSE_BYTES).await
                {
                    if health.status.as_deref() == Some("ok") {
                        return ProbeOutcome::LimitedRustBackend {
                            status_code,
                            latency_ms,
                            detail: format!(
                                "{base} answered /healthz with {{\"status\":\"ok\"}}, but /api/test_auth returned HTTP 404. \
                                 The legacy prototype Rust server does not implement PocketRisu's application API (auth, SQLite storage, assets, proxy). \
                                 Connect PocketRisu Desktop to a current pocketrisu-server or server/node/server.cjs backend."
                            ),
                        };
                    }
                }
            }
        }
    }

    ProbeOutcome::Incompatible {
        status_code,
        latency_ms,
        detail: format!(
            "Server at {base} responded to /api/test_auth with HTTP {status_code}. Expected a PocketRisu backend returning HTTP 200."
        ),
    }
}

fn classify_reqwest_error(err: &reqwest::Error, base_url: &str) -> (String, String) {
    if err.is_timeout() {
        return (
            "timeout".to_string(),
            format!("Timed out waiting for PocketRisu backend at {base_url}."),
        );
    }
    if err.is_connect() {
        return (
            "connection_refused".to_string(),
            format!(
                "Could not connect to PocketRisu backend at {base_url}. Make sure the server is running and listening on that address."
            ),
        );
    }
    (
        "network_error".to_string(),
        format!("Request to {base_url} failed: {err}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIDITCCAgmgAwIBAgIUaFOmS1TOkFlWzXGMMqHidDsCmLAwDQYJKoZIhvcNAQEL
BQAwIDEeMBwGA1UEAwwVcG9ja2V0cmlzdS10ZXN0LmxvY2FsMB4XDTI2MTIwNDA4
NTg0MFoXDTM2MTIwMTA4NTg0MFowIDEeMBwGA1UEAwwVcG9ja2V0cmlzdS10ZXN0
LmxvY2FsMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAtWi0vlfrPZN5
ws8+TrjR2KR7FyGmrEVG/88KeHEWoJrwlu5SehFqoCtneKzx8EZ//VodBNHBpFKR
UN8fCQ/8qfNVuFElBEZStonNQvRyYa9+H/W1omasBff+OXYQ3qf3QhyFEiHWzMM3
VcAZxd01/Iup/x1UtNYjvQ8mk6JU8H227azNpKjQbipw07BSNVN5O/J8ZvdajXnw
HAFWed98z69DXU37cYic54GotQR5IWV2WfEO1AtrZIV8GZ45Vkl45CtDaATtRbqe
BKQqdZCzI5fzpBkWjm/jSLzKCQVZolmaPAA1BSSR3DpXovwFRIniyxkW4BpG90oC
jWgugZGPvwIDAQABo1MwUTAdBgNVHQ4EFgQU5NYVJQHQgjPIMoEPJ/CMOqhoirow
HwYDVR0jBBgwFoAU5NYVJQHQgjPIMoEPJ/CMOqhoirowDwYDVR0TAQH/BAUwAwEB
/zANBgkqhkiG9w0BAQsFAAOCAQEATPs2RIyaWCqXv7qgh0idjnaDYjPtR1CC1fJ4
4Oqx09dABufMK1wA5X7i2X/Rc0usWaqieuqA98vg5fbS4i8xKkU1EGrYG0JuIYSQ
qAP/bwdJVKwQHLIJqeODV27YN+Ou+pB/eRndIgZtGq0DAUQ/TdmGOFzLqKy66gkI
IENyrdOQjVklOvkbfUZAumMN0rwxCsQpn4I+OV9fePsPlTS1TdWeynJMop7PK1Lt
FKVtv8xGNsAAHjsw7luGngVPrawuX8GZ55m/GTRoCgTFVCN2rjNqHbWfODdTY0su
20ogQqRkGwSumYZ/hhq60dQT5aeKJ7ySDWlpK1CqaWsjGm9fbg==
-----END CERTIFICATE-----
";

    #[test]
    fn loads_valid_pem_ca_cert_and_rejects_missing_or_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let valid_path = dir.path().join("ca.pem");
        fs::write(&valid_path, TEST_CA_PEM).unwrap();

        load_custom_ca_cert(&valid_path).expect("valid PEM should parse");
        let single = load_custom_ca_bundle(&valid_path).expect("valid PEM bundle should parse");
        build_probe_client_with_ca_bundle(Duration::from_secs(4), Some(&single))
            .expect("client with custom CA should build");
        build_probe_client_with_ca_bundle(Duration::from_secs(4), None)
            .expect("client without custom CA should build");

        let bundle_path = dir.path().join("bundle.pem");
        fs::write(&bundle_path, format!("{TEST_CA_PEM}\n{TEST_CA_PEM}")).unwrap();
        let bundle = load_custom_ca_bundle(&bundle_path).expect("multi-cert bundle should parse");
        assert_eq!(bundle.reqwest_certs.len(), 2);
        build_probe_client_with_ca_bundle(Duration::from_secs(4), Some(&bundle))
            .expect("client with custom CA bundle should build");

        let missing_err = load_custom_ca_cert(&dir.path().join("missing.pem")).unwrap_err();
        assert!(missing_err.contains("Failed to read custom CA certificate"));

        let invalid_path = dir.path().join("bad.pem");
        fs::write(&invalid_path, "not a pem certificate").unwrap();
        let invalid_err = load_custom_ca_cert(&invalid_path).unwrap_err();
        assert!(invalid_err.contains("Failed to parse PEM CA certificate"));

        let corrupt = "-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----\n";
        for contents in [corrupt.to_string(), format!("{TEST_CA_PEM}\n{corrupt}")] {
            fs::write(&invalid_path, contents).unwrap();
            let err = load_custom_ca_bundle(&invalid_path).unwrap_err();
            assert!(err.contains("Failed to parse PEM CA certificate"));
        }
    }

    #[tokio::test]
    async fn rejects_oversized_probe_json_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let big = format!(
                "{{\"status\":\"success\",\"pad\":\"{}\"}}",
                "a".repeat(MAX_PROBE_RESPONSE_BYTES + 1024)
            );
            let header = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                big.len()
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock.write_all(big.as_bytes()).await;
        });

        let client = build_probe_client_with_ca_bundle(Duration::from_secs(4), None).unwrap();
        let outcome = probe_backend(&client, &format!("http://{addr}")).await;
        assert!(matches!(outcome, ProbeOutcome::Incompatible { status_code: 200, .. }));
    }

    async fn spawn_probe_test_server(router: axum::Router) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn bounds_probe_responses_and_rejects_redirects() {
        use axum::body::Body;
        use axum::http::{header, StatusCode};
        use axum::response::Response;
        use axum::routing::get;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_clone = Arc::clone(&target_hits);
        let target_router = axum::Router::new().route(
            "/api/test_auth",
            get(move || {
                let hits = Arc::clone(&target_hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    r#"{"status":"success"}"#
                }
            }),
        );
        let target_addr = spawn_probe_test_server(target_router).await;

        let huge_body = format!(
            "{{\"status\":\"success\",\"pad\":\"{}\"}}",
            "a".repeat(MAX_PROBE_RESPONSE_BYTES + 1024)
        );
        let huge_fixed = huge_body.clone();
        let huge_chunked = huge_body.clone();
        let huge_healthz = huge_body;

        let fixed_addr = spawn_probe_test_server(axum::Router::new().route(
            "/api/test_auth",
            get(move || {
                let body = huge_fixed.clone();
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

        let chunked_addr = spawn_probe_test_server(axum::Router::new().route(
            "/api/test_auth",
            get(move || {
                let body = huge_chunked.clone();
                async move {
                    let mid = body.len() / 2;
                    let chunks = vec![
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(body[..mid].to_string())),
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(body[mid..].to_string())),
                    ];
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from_stream(futures_util::stream::iter(chunks)))
                        .unwrap()
                }
            }),
        ))
        .await;

        let healthz_addr = spawn_probe_test_server(axum::Router::new().route(
            "/healthz",
            get(move || {
                let body = huge_healthz.clone();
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

        let redirect_addr = spawn_probe_test_server(axum::Router::new().route(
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

        let client = build_probe_client_with_ca_bundle(Duration::from_secs(4), None).unwrap();

        match probe_backend(&client, &format!("http://{fixed_addr}")).await {
            ProbeOutcome::Incompatible { status_code, .. } => assert_eq!(status_code, 200),
            other => panic!("expected Incompatible for oversized fixed probe, got {other:?}"),
        }
        match probe_backend(&client, &format!("http://{chunked_addr}")).await {
            ProbeOutcome::Incompatible { status_code, .. } => assert_eq!(status_code, 200),
            other => panic!("expected Incompatible for oversized chunked probe, got {other:?}"),
        }
        match probe_backend(&client, &format!("http://{healthz_addr}")).await {
            ProbeOutcome::Incompatible { status_code, .. } => assert_eq!(status_code, 404),
            other => panic!("expected Incompatible for oversized healthz, got {other:?}"),
        }
        match probe_backend(&client, &format!("http://{redirect_addr}")).await {
            ProbeOutcome::Incompatible { status_code, .. } => assert_eq!(status_code, 302),
            other => panic!("expected Incompatible for 302 redirect, got {other:?}"),
        }
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    }
}
