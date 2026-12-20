//! Optional HTTPS: loads the same `server/node/ssl/certificate/server.{crt,key}`
//! pair server.cjs uses and serves the axum router over tokio-rustls + hyper.

use std::fs;
use std::future::Future;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::net::SocketAddr;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt as _;

/// Relative directory holding the optional self-signed certificate pair.
pub const SSL_CERT_REL_DIR: &str = "server/node/ssl/certificate";
/// Maximum size accepted for a TLS certificate file (1 MiB).
pub const MAX_TLS_CERT_BYTES: u64 = 1024 * 1024;
/// Maximum size accepted for a TLS private key file (256 KiB).
pub const MAX_TLS_KEY_BYTES: u64 = 256 * 1024;
/// Maximum number of concurrent accepted HTTP/HTTPS connections.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 1024;
/// Timeout for completing an incoming TLS handshake.
pub const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout for reading HTTP/1.1 request headers (slowloris mitigation).
pub const HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum HTTP/1.1 per-connection buffer size (64 KiB).
pub const HTTP_MAX_BUF_SIZE: usize = 64 * 1024;

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| !meta.file_type().is_symlink() && meta.file_type().is_file())
        .unwrap_or(false)
}

fn read_bounded_tls_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to access {label}: {}", e.kind()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!("{label} must be a regular non-symlink file"));
    }
    if meta.len() > max_bytes {
        return Err(format!("{label} exceeds maximum size ({max_bytes} bytes)"));
    }
    let file = fs::File::open(path)
        .map_err(|e| format!("failed to open {label}: {}", e.kind()))?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read {label}: {}", e.kind()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("{label} exceeds maximum size ({max_bytes} bytes)"));
    }
    Ok(buf)
}

/// Default certificate paths (mirrors server.cjs `sslPath`), present only.
pub fn default_cert_paths(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let dir = cwd.join(SSL_CERT_REL_DIR);
    let (crt, key) = (dir.join("server.crt"), dir.join("server.key"));
    if is_regular_non_symlink(&crt) && is_regular_non_symlink(&key) {
        Some((crt, key))
    } else {
        None
    }
}

pub fn load_acceptor(crt_path: &Path, key_path: &Path) -> Result<TlsAcceptor, String> {
    let crt_bytes = read_bounded_tls_file(crt_path, MAX_TLS_CERT_BYTES, "TLS certificate")?;
    let key_bytes = read_bounded_tls_file(key_path, MAX_TLS_KEY_BYTES, "TLS private key")?;

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&crt_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "failed to parse TLS certificate PEM".to_string())?;
    if certs.is_empty() {
        return Err("no certificates found in TLS certificate PEM".to_string());
    }

    let key = PrivateKeyDer::from_pem_slice(&key_bytes)
        .map_err(|_| "failed to parse TLS private key PEM".to_string())?;

    // ring is the crypto backend this build links; rustls 0.23.48 deprecates its
    // provider only for missing post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "failed to configure TLS protocol versions".to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|_| "invalid TLS certificate or private key".to_string())?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn serve_io<I>(
    io: I,
    remote_addr: SocketAddr,
    app: Router,
    mut stop: tokio::sync::watch::Receiver<bool>,
    _drain: tokio::sync::mpsc::Sender<()>,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = tower::service_fn(move |mut req: axum::http::Request<Incoming>| {
        let svc = app.clone();
        req.extensions_mut().insert(ConnectInfo(remote_addr));
        let req = req.map(axum::body::Body::new);
        async move { svc.oneshot(req).await }
    });
    let conn = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HTTP_HEADER_READ_TIMEOUT)
        .max_buf_size(HTTP_MAX_BUF_SIZE)
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(service))
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        res = conn.as_mut() => { let _ = res; }
        _ = stop.changed() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}

async fn serve_listener(
    listener: TcpListener,
    acceptor: Option<TlsAcceptor>,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let (drain_tx, mut drain_rx) = tokio::sync::mpsc::channel::<()>(1);
    let conn_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                let _ = stop_tx.send(true);
                break;
            }
            accepted = listener.accept() => {
                let (tcp_stream, remote_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("[Server] accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Ok(permit) = conn_limit.clone().try_acquire_owned() else {
                    drop(tcp_stream);
                    continue;
                };

                let acceptor = acceptor.clone();
                let app = app.clone();
                let mut stop = stop_rx.clone();
                let drain = drain_tx.clone();

                tokio::spawn(async move {
                    let _permit = permit;
                    if let Some(acceptor) = acceptor {
                        let hs = tokio::select! {
                            biased;
                            _ = stop.changed() => return,
                            res = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(tcp_stream)) => res,
                        };
                        let Ok(Ok(tls_stream)) = hs else { return };
                        serve_io(tls_stream, remote_addr, app, stop, drain).await;
                    } else {
                        serve_io(tcp_stream, remote_addr, app, stop, drain).await;
                    }
                });
            }
        }
    }

    drop(drain_tx);
    let _ = tokio::time::timeout(Duration::from_secs(5), drain_rx.recv()).await;
}

pub async fn serve_http(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    serve_listener(listener, None, app, shutdown).await;
}

pub async fn serve_https(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    serve_listener(listener, Some(acceptor), app, shutdown).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_acceptor_rejects_oversized_and_redacts_paths() {
        let dir = std::env::temp_dir().join(format!("prust-tls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let big_crt = dir.join("secret_host_cert_name.crt");
        let ok_key = dir.join("secret_host_key_name.key");
        fs::write(&big_crt, vec![b'A'; (MAX_TLS_CERT_BYTES + 1) as usize]).unwrap();
        fs::write(&ok_key, b"-----BEGIN PRIVATE KEY-----\n").unwrap();

        let err = load_acceptor(&big_crt, &ok_key).err().expect("oversized cert must fail");
        assert!(err.contains("exceeds maximum size"), "unexpected err: {err}");
        assert!(!err.contains("secret_host_cert_name"), "path leaked: {err}");

        let bad_crt = dir.join("bad_cert_name.crt");
        let big_key = dir.join("bad_key_name.key");
        fs::write(&bad_crt, b"not a pem").unwrap();
        fs::write(&big_key, vec![b'K'; (MAX_TLS_KEY_BYTES + 1) as usize]).unwrap();
        let err_key = load_acceptor(&bad_crt, &big_key).err().expect("oversized key must fail");
        assert!(err_key.contains("exceeds maximum size"), "unexpected err: {err_key}");
        assert!(!err_key.contains("bad_key_name"), "path leaked: {err_key}");

        let small_key = dir.join("small_bad_key.key");
        fs::write(&small_key, b"not a key").unwrap();
        let err_parse = load_acceptor(&bad_crt, &small_key).err().expect("invalid PEM must fail");
        assert!(!err_parse.contains("bad_cert_name"), "path leaked: {err_parse}");

        #[cfg(unix)]
        {
            let link_crt = dir.join("link.crt");
            std::os::unix::fs::symlink(&bad_crt, &link_crt).unwrap();
            let err_sym = load_acceptor(&link_crt, &small_key).err().expect("symlink cert must fail");
            assert!(err_sym.contains("non-symlink"), "unexpected symlink err: {err_sym}");

            let cert_dir = dir.join(SSL_CERT_REL_DIR);
            fs::create_dir_all(&cert_dir).unwrap();
            std::os::unix::fs::symlink(&bad_crt, cert_dir.join("server.crt")).unwrap();
            fs::write(cert_dir.join("server.key"), b"key").unwrap();
            assert!(default_cert_paths(&dir).is_none());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_acceptor_accepts_committed_fixtures() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls");
        assert!(load_acceptor(&dir.join("server.crt"), &dir.join("server.key")).is_ok());
    }
}
