//! Optional HTTPS: loads the same `server/node/ssl/certificate/server.{crt,key}`
//! pair server.cjs uses and serves the axum router over tokio-rustls + hyper.

use std::fs;
use std::future::Future;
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
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt as _;

/// Relative directory holding the optional self-signed certificate pair.
pub const SSL_CERT_REL_DIR: &str = "server/node/ssl/certificate";

/// Default certificate paths (mirrors server.cjs `sslPath`), present only.
pub fn default_cert_paths(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let dir = cwd.join(SSL_CERT_REL_DIR);
    let (crt, key) = (dir.join("server.crt"), dir.join("server.key"));
    if crt.exists() && key.exists() {
        Some((crt, key))
    } else {
        None
    }
}

pub fn load_acceptor(crt_path: &Path, key_path: &Path) -> Result<TlsAcceptor, String> {
    let crt_bytes =
        fs::read(crt_path).map_err(|e| format!("failed to read {}: {e}", crt_path.display()))?;
    let key_bytes =
        fs::read(key_path).map_err(|e| format!("failed to read {}: {e}", key_path.display()))?;

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&crt_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse {}: {e}", crt_path.display()))?;
    if certs.is_empty() {
        return Err(format!("no certificates found in {}", crt_path.display()));
    }

    let key = PrivateKeyDer::from_pem_slice(&key_bytes)
        .map_err(|e| format!("failed to parse {}: {e}", key_path.display()))?;

    // ring is the crypto backend this build links; rustls 0.23.48 deprecates its
    // provider only for missing post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("failed to configure TLS versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("invalid TLS certificate or private key: {e}"))?;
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
        .header_read_timeout(Duration::from_secs(60))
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

                let acceptor = acceptor.clone();
                let app = app.clone();
                let mut stop = stop_rx.clone();
                let drain = drain_tx.clone();

                tokio::spawn(async move {
                    if let Some(acceptor) = acceptor {
                        let hs = tokio::select! {
                            biased;
                            _ = stop.changed() => return,
                            res = tokio::time::timeout(Duration::from_secs(15), acceptor.accept(tcp_stream)) => res,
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
