use crate::config::{
    backend_cookie_prefix_with_salt, clear_saved_config_and_persist_port,
    deterministic_port_for_backend, ensure_cookie_salt, load_saved_config, persist_backend_port,
    resolve_backend_config, save_config_and_port, validate_and_normalize_backend_url, ConfigSource,
    ResolvedBackendConfig, DEFAULT_BACKEND_URL, ENV_BRIDGE_PORT, STABLE_ORIGIN_PORT_BASE,
    STABLE_ORIGIN_PORT_SPAN,
};
#[cfg(not(windows))]
use crate::probe::build_rustls_client_config;
use crate::probe::{
    build_probe_client_with_ca_bundle, configure_client_tls, load_custom_ca_bundle_from_env,
    probe_backend, ProbeOutcome,
};
use crate::setup_page::render_setup_page;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::ws::{
    CloseFrame as AxumCloseFrame, Message as AxumWsMessage, WebSocket, WebSocketUpgrade,
};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch, Mutex as TokioMutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame as TungsteniteCloseFrame;
use tokio_tungstenite::tungstenite::{Error as TungsteniteError, Message as TungsteniteMessage};
use tokio_tungstenite::Connector as WsConnector;
use url::Url;
use uuid::Uuid;

pub const DESKTOP_TOKEN_HEADER: &str = "x-desktop-token";
pub const BRIDGE_HOP_HEADER: &str = "x-pocketrisu-bridge-hop";
const CONTROL_LISTENER_KEY: &str = "__control__";
const STAGED_DOWNLOAD_TTL: Duration = Duration::from_secs(180);
const MAX_STAGED_DOWNLOADS: usize = 4;
const MAX_STAGED_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_STAGED_BYTES: u64 = 256 * 1024 * 1024;
const STAGED_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const SMALL_PROXY_BODY_LIMIT: u64 = 64 * 1024;
const WS_RELAY_SEND_TIMEOUT: Duration = Duration::from_secs(15);
const WS_RELAY_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

const APP_DOCUMENT_BASELINE_CSP: &str =
    "object-src 'none'; base-uri 'self'; frame-ancestors 'none'";

fn setup_page_csp(nonce: &str) -> String {
    format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

#[derive(Clone)]
pub enum AssetSource {
    #[cfg(feature = "desktop-shell")]
    TauriBundled(tauri::AppHandle),
    ViteDevProxy {
        dev_url: String,
    },
    Directory(PathBuf),
}

pub struct BridgeOptions {
    /// Optional exclusion port (from `POCKETRISU_DESKTOP_BRIDGE_PORT`) so a newly bound stable
    /// backend origin never reuses a legacy or explicitly avoided loopback port.
    /// When `None`, derives and persists a stable deterministic loopback port per backend URL
    /// so WebView `localStorage`/IndexedDB survive relaunches and stay isolated across backends.
    pub fixed_port: Option<u16>,
    pub config_dir: PathBuf,
    pub env_backend_url: Option<String>,
    pub asset_source: AssetSource,
    pub app_version: String,
    pub addr_file: Option<PathBuf>,
}

#[derive(Clone)]
struct ActiveSelection {
    backend_url: String,
    source: ConfigSource,
    origin: String,
    port: u16,
}

struct ManagedListener {
    addr: SocketAddr,
    origin: String,
    cancel_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

#[derive(Clone)]
struct StagedDownload {
    filename: String,
    file_path: PathBuf,
    size: u64,
    created_at: std::time::Instant,
    nav_probed: bool,
}

#[derive(Default)]
struct StagedDownloadStore {
    entries: HashMap<String, StagedDownload>,
    reserved_bytes: u64,
    active_paths: HashMap<PathBuf, usize>,
}

struct SharedBridgeCore {
    fixed_port: Option<u16>,
    config_dir: PathBuf,
    staged_dir: PathBuf,
    env_backend_url: Option<String>,
    env_override_error: Option<String>,
    control_origin: String,
    control_port: u16,
    asset_source: AssetSource,
    proxy_client: reqwest::Client,
    probe_client: reqwest::Client,
    ws_connector: Option<WsConnector>,
    desktop_token: String,
    cookie_salt: String,
    app_version: String,
    addr_file: Option<PathBuf>,
    active: StdRwLock<ActiveSelection>,
    shutdown_senders: StdMutex<HashMap<String, oneshot::Sender<()>>>,
    listener_cancels: StdMutex<HashMap<String, watch::Sender<bool>>>,
    listeners: TokioMutex<HashMap<String, ManagedListener>>,
    staged_downloads: StdMutex<StagedDownloadStore>,
    #[allow(dead_code)]
    static_etag_cache: StdRwLock<HashMap<String, String>>,
}

#[derive(Clone)]
struct ControlState {
    core: Arc<SharedBridgeCore>,
    listen_port: u16,
}

#[derive(Clone)]
enum ListenerTarget {
    /// Normal stable-origin mode: listener is permanently pinned to one backend URL + cookie namespace.
    Pinned {
        backend_url: String,
        cookie_prefix: String,
    },
}

#[derive(Clone)]
struct ListenerState {
    core: Arc<SharedBridgeCore>,
    listen_port: u16,
    target: ListenerTarget,
    cancel_rx: watch::Receiver<bool>,
}

pub struct BridgeHandle {
    pub addr: SocketAddr,
    pub base_url: String,
    pub control_addr: SocketAddr,
    pub control_base_url: String,
    pub desktop_token: String,
    core: Arc<SharedBridgeCore>,
}

impl BridgeHandle {
    pub fn active_base_url(&self) -> String {
        self.core
            .active
            .read()
            .map(|a| a.origin.clone())
            .unwrap_or_else(|_| self.base_url.clone())
    }

    pub fn control_base_url(&self) -> String {
        self.control_base_url.clone()
    }

    pub fn active_backend_url(&self) -> String {
        self.core
            .active
            .read()
            .map(|a| a.backend_url.clone())
            .unwrap_or_default()
    }

    pub fn shutdown(&mut self) {
        let mut cancels = self
            .core
            .listener_cancels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, cancel_tx) in cancels.drain() {
            let _ = cancel_tx.send(true);
        }
        drop(cancels);

        let mut senders = self
            .core
            .shutdown_senders
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, tx) in senders.drain() {
            let _ = tx.send(());
        }
        drop(senders);

        let paths: Vec<PathBuf> = {
            let mut store = self
                .core
                .staged_downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            store
                .entries
                .drain()
                .map(|(_, entry)| entry.file_path)
                .collect()
        };
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir_all(&self.core.staged_dir);
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopStatusResponse {
    backend_url: String,
    source: ConfigSource,
    app_version: String,
    target_origin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_override_error: Option<String>,
    probe: ProbeOutcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackendUrlPayload {
    backend_url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProbePayloadResponse {
    backend_url: String,
    probe: ProbeOutcome,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn collect_control_reserved_ports(resolved: &ResolvedBackendConfig) -> HashSet<u16> {
    let mut reserved: HashSet<u16> = resolved.backend_ports.values().copied().collect();
    reserved.insert(deterministic_port_for_backend(&resolved.backend_url));
    reserved.extend(loopback_port_of(&resolved.backend_url));
    reserved.extend(resolved.saved_url.as_deref().and_then(loopback_port_of));
    reserved.extend(
        resolved
            .backend_ports
            .keys()
            .filter_map(|url| loopback_port_of(url)),
    );
    reserved
}

async fn bind_control_listener(
    fixed_port: Option<u16>,
    reserved_ports: &HashSet<u16>,
) -> Result<(TcpListener, SocketAddr, String), String> {
    let mut deferred_fallback: Option<(TcpListener, SocketAddr)> = None;
    for _ in 0..32 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|err| {
            format!("Failed to bind local desktop control listener on 127.0.0.1:0: {err}")
        })?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("Failed to inspect local desktop control address: {err}"))?;
        let port = addr.port();
        if fixed_port != Some(port) && !reserved_ports.contains(&port) {
            let origin = format!("http://127.0.0.1:{port}");
            return Ok((listener, addr, origin));
        }
        deferred_fallback.get_or_insert((listener, addr));
    }

    if let Some((listener, addr)) = deferred_fallback {
        let origin = format!("http://127.0.0.1:{}", addr.port());
        return Ok((listener, addr, origin));
    }

    Err("Failed to bind local desktop control listener.".to_string())
}

#[cfg(windows)]
fn build_ws_connector(ca_pem: Option<&[u8]>) -> Result<Option<WsConnector>, String> {
    let mut builder = native_tls::TlsConnector::builder();
    if let Some(pem_bytes) = ca_pem {
        let pem_str = std::str::from_utf8(pem_bytes)
            .map_err(|err| format!("Custom CA PEM is not valid UTF-8: {err}"))?;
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
                    return Err("Custom CA PEM contains truncated certificate block".to_string());
                };
                let end_idx = begin_idx + end_rel + end_marker.len();
                let cert = native_tls::Certificate::from_pem(&pem_str.as_bytes()[begin_idx..end_idx])
                    .map_err(|err| {
                        format!("Failed to parse custom CA certificate for WebSocket TLS: {err}")
                    })?;
                builder.add_root_certificate(cert);
                parsed_count += 1;
                cursor = end_idx;
            }
        }
        if parsed_count == 0 {
            return Err(
                "No PEM certificates found in custom CA bundle for WebSocket TLS".to_string(),
            );
        }
    }
    let tls = builder
        .build()
        .map_err(|err| format!("Failed to construct WebSocket TLS connector: {err}"))?;
    Ok(Some(WsConnector::NativeTls(tls)))
}

#[cfg(not(windows))]
fn build_ws_connector(ca_pem: Option<&[u8]>) -> Result<Option<WsConnector>, String> {
    let config = build_rustls_client_config(ca_pem)
        .map_err(|err| format!("Failed to construct WebSocket TLS connector: {err}"))?;
    Ok(Some(WsConnector::Rustls(Arc::new(config))))
}

pub async fn start_bridge(options: BridgeOptions) -> Result<BridgeHandle, String> {
    let config_dir_resolve = options.config_dir.clone();
    let env_url_resolve = options.env_backend_url.clone();
    let (resolved, cookie_salt) = tokio::task::spawn_blocking(move || {
        let resolved = resolve_backend_config(&config_dir_resolve, env_url_resolve.as_deref());
        let cookie_salt = match ensure_cookie_salt(&config_dir_resolve) {
            Ok(salt) => salt,
            Err(err) => {
                eprintln!(
                    "[PocketRisu Desktop] Failed to persist cookie salt ({err}); using ephemeral salt"
                );
                format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
            }
        };
        (resolved, cookie_salt)
    })
    .await
    .map_err(|err| format!("Failed to load backend config: {err}"))?;

    if let Some(ref err) = resolved.env_override_error {
        eprintln!("[PocketRisu Desktop] {err}");
    }

    let staged_dir = options.config_dir.join(".staged-downloads");
    let staged_cleanup = staged_dir.clone();
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(staged_cleanup)).await;

    let fixed_port = options.fixed_port.filter(|p| *p > 0);
    let reserved_for_control = collect_control_reserved_ports(&resolved);
    let (control_tcp, control_addr, control_origin) =
        bind_control_listener(fixed_port, &reserved_for_control).await?;

    let ca_bundle = load_custom_ca_bundle_from_env()?;
    let client_builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .tcp_nodelay(true)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .tcp_keepalive_interval(Some(Duration::from_secs(10)))
        .tcp_keepalive_retries(Some(3))
        .pool_idle_timeout(Some(Duration::from_secs(4)))
        .pool_max_idle_per_host(16)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .redirect(reqwest::redirect::Policy::none());
    let proxy_client = configure_client_tls(client_builder, ca_bundle.as_ref())
        .and_then(|builder| builder.build().map_err(|err| err.to_string()))
        .map_err(|err| format!("Failed to construct HTTP proxy client: {err}"))?;

    let probe_client = build_probe_client_with_ca_bundle(Duration::from_secs(4), ca_bundle.as_ref())?;
    let ws_connector = build_ws_connector(ca_bundle.as_ref().map(|b| b.pem.as_slice()))?;
    let desktop_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

    let core = Arc::new(SharedBridgeCore {
        fixed_port,
        config_dir: options.config_dir,
        staged_dir,
        env_backend_url: options.env_backend_url,
        env_override_error: resolved.env_override_error,
        control_origin: control_origin.clone(),
        control_port: control_addr.port(),
        asset_source: options.asset_source,
        proxy_client,
        probe_client,
        ws_connector,
        desktop_token: desktop_token.clone(),
        cookie_salt,
        app_version: options.app_version,
        addr_file: options.addr_file,
        active: StdRwLock::new(ActiveSelection {
            backend_url: resolved.backend_url.clone(),
            source: resolved.source,
            origin: String::new(),
            port: 0,
        }),
        shutdown_senders: StdMutex::new(HashMap::new()),
        listener_cancels: StdMutex::new(HashMap::new()),
        listeners: TokioMutex::new(HashMap::new()),
        staged_downloads: StdMutex::new(StagedDownloadStore::default()),
        static_etag_cache: StdRwLock::new(HashMap::new()),
    });

    let weak_core = Arc::downgrade(&core);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(strong_core) = weak_core.upgrade() else {
                break;
            };
            sweep_staged_downloads(&strong_core).await;
        }
    });

    let (addr, origin) = switch_backend_listener(
        &core,
        &resolved.backend_url,
        resolved.source,
        SwitchPersist::StartupPortOnly,
    )
    .await
    .map_err(|err| err.into_message())?;

    let control_state = ControlState {
        core: Arc::clone(&core),
        listen_port: control_addr.port(),
    };
    let control_app = control_router(control_state);
    let (ctrl_shutdown_tx, ctrl_shutdown_rx) = oneshot::channel::<()>();
    core.shutdown_senders
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(CONTROL_LISTENER_KEY.to_string(), ctrl_shutdown_tx);
    tokio::spawn(async move {
        let control_listener = control_tcp.tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
        let server = axum::serve(control_listener, control_app).with_graceful_shutdown(async {
            let _ = ctrl_shutdown_rx.await;
        });
        if let Err(err) = server.await {
            eprintln!("[PocketRisu Desktop] Control server error: {err}");
        }
    });

    Ok(BridgeHandle {
        addr,
        base_url: origin,
        control_addr,
        control_base_url: control_origin,
        desktop_token,
        core,
    })
}

fn control_router(state: ControlState) -> Router {
    Router::new()
        .route("/__desktop/setup", get(handle_setup_page))
        .route("/__desktop/api/status", get(handle_desktop_status))
        .route("/__desktop/api/probe", post(handle_desktop_probe))
        .route("/__desktop/api/config", post(handle_desktop_config))
        .route("/__desktop/api/reset", post(handle_desktop_reset))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

fn app_router(state: ListenerState) -> Router {
    Router::new()
        .fallback(handle_fallback)
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

#[derive(Clone, Copy)]
enum SwitchPersist {
    StartupPortOnly,
    SaveConfig,
    ClearSavedConfig,
}

enum SwitchError {
    Conflict(String),
    Storage(String),
}

impl SwitchError {
    fn into_message(self) -> String {
        match self {
            SwitchError::Conflict(msg) | SwitchError::Storage(msg) => msg,
        }
    }
}

/// The TCP port of `url` when its host is a loopback address
/// (`localhost`, `127.0.0.0/8`, `::1`), else `None`.
fn loopback_port_of(url: &str) -> Option<u16> {
    let parsed = Url::parse(url).ok()?;
    let is_loopback = match parsed.host()? {
        url::Host::Domain(d) => {
            let d = d.trim_end_matches('.');
            d.eq_ignore_ascii_case("localhost") || d.to_ascii_lowercase().ends_with(".localhost")
        }
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    };
    if is_loopback {
        parsed.port_or_known_default()
    } else {
        None
    }
}

async fn bind_stable_loopback_port(
    config_dir: &Path,
    normalized_backend_url: &str,
    fixed_port: Option<u16>,
    control_port: u16,
) -> Result<TcpListener, String> {
    let config_dir_owned = config_dir.to_path_buf();
    let saved_ports = tokio::task::spawn_blocking(move || {
        load_saved_config(&config_dir_owned)
            .map(|cfg| cfg.backend_ports)
            .unwrap_or_default()
    })
    .await
    .map_err(|err| format!("Failed to load saved desktop config: {err}"))?;
    // A loopback backend's own port must never become its bridge origin port:
    // the bridge would occupy the port the backend needs and then proxy to
    // itself forever.
    let own_backend_port = loopback_port_of(normalized_backend_url);

    // If this backend already has a persisted origin port, bind that exact port.
    // Never silently replace an occupied persisted port, because switching origins would
    // silently orphan the backend's WebView localStorage/IndexedDB state.
    if let Some(&persisted_port) = saved_ports
        .get(normalized_backend_url)
        .filter(|port| Some(**port) != fixed_port && Some(**port) != own_backend_port)
    {
        return TcpListener::bind(("127.0.0.1", persisted_port))
            .await
            .map_err(|err| {
                format!(
                    "Saved desktop origin port 127.0.0.1:{persisted_port} for backend \
                     '{normalized_backend_url}' is already in use ({err}). Close the process \
                     using that port (or another PocketRisu Desktop instance), or launch with \
                     {ENV_BRIDGE_PORT}={persisted_port} to assign a fresh origin port."
                )
            });
    }

    // Legacy fixed-port origins may already contain another backend's storage.
    // Never assign them to a backend without an existing explicit reservation.

    // Reserve every port already owned by any other backend URL (plus the isolated control port)
    // so two backends that hash to the same preferred port can never share one WebView origin.
    let mut reserved_ports: HashSet<u16> = saved_ports
        .iter()
        .filter(|(url, _)| url.as_str() != normalized_backend_url)
        .map(|(_, &port)| port)
        .collect();
    reserved_ports.insert(control_port);
    if let Some(port) = fixed_port {
        reserved_ports.insert(port);
    }
    // Every loopback backend's listening port (this one and any saved one).
    reserved_ports.extend(own_backend_port);
    reserved_ports.extend(saved_ports.keys().filter_map(|url| loopback_port_of(url)));

    let base_port = deterministic_port_for_backend(normalized_backend_url);
    let mut bind_attempts = 0usize;
    for step in 0..STABLE_ORIGIN_PORT_SPAN {
        let offset = ((base_port - STABLE_ORIGIN_PORT_BASE) + step) % STABLE_ORIGIN_PORT_SPAN;
        let candidate = STABLE_ORIGIN_PORT_BASE + offset;
        if reserved_ports.contains(&candidate) {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", candidate)).await {
            return Ok(listener);
        }
        bind_attempts += 1;
        if bind_attempts >= 256 {
            break;
        }
    }

    for _ in 0..32 {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|err| format!("Failed to bind local desktop bridge on 127.0.0.1:0: {err}"))?;
        if let Ok(addr) = listener.local_addr() {
            if !reserved_ports.contains(&addr.port()) {
                return Ok(listener);
            }
        }
    }

    Err(format!(
        "Failed to allocate a distinct loopback origin port for backend '{normalized_backend_url}'."
    ))
}

async fn persist_switch_selection(
    config_dir: &Path,
    persist: SwitchPersist,
    normalized: &str,
    port_for_cfg: Option<u16>,
) -> Result<(), SwitchError> {
    let dir = config_dir.to_path_buf();
    let url = normalized.to_string();
    tokio::task::spawn_blocking(move || match persist {
        SwitchPersist::StartupPortOnly => {
            if let Some(p) = port_for_cfg {
                persist_backend_port(&dir, &url, p).map_err(SwitchError::Storage)?;
            }
            Ok(())
        }
        SwitchPersist::SaveConfig => save_config_and_port(&dir, &url, port_for_cfg)
            .map(|_| ())
            .map_err(SwitchError::Storage),
        SwitchPersist::ClearSavedConfig => {
            clear_saved_config_and_persist_port(&dir, &url, port_for_cfg)
                .map_err(SwitchError::Storage)
        }
    })
    .await
    .map_err(|err| SwitchError::Storage(format!("Failed saving desktop config: {err}")))?
}

async fn switch_backend_listener(
    core: &Arc<SharedBridgeCore>,
    backend_url: &str,
    source: ConfigSource,
    persist: SwitchPersist,
) -> Result<(SocketAddr, String), SwitchError> {
    let normalized =
        validate_and_normalize_backend_url(backend_url).map_err(SwitchError::Conflict)?;
    let listener_key = normalized.clone();

    // Hold `core.listeners` through teardown + active update + addr_file write so concurrent
    // switches serialize strictly end-to-end and never bind colliding ports or leave stale state.
    let mut listeners = core.listeners.lock().await;
    let (addr, origin) = if let Some(existing) = listeners.get(&listener_key) {
        let port_for_cfg = Some(existing.addr.port());
        persist_switch_selection(&core.config_dir, persist, &normalized, port_for_cfg).await?;
        (existing.addr, existing.origin.clone())
    } else {
        let tcp = bind_stable_loopback_port(
            &core.config_dir,
            &normalized,
            core.fixed_port,
            core.control_port,
        )
        .await
        .map_err(SwitchError::Conflict)?;
        let addr = tcp.local_addr().map_err(|err| {
            SwitchError::Conflict(format!("Failed to inspect local bridge address: {err}"))
        })?;
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let port_for_cfg = Some(addr.port());

        // Persist BEFORE spawning the new task or updating active state so disk errors abort cleanly.
        persist_switch_selection(&core.config_dir, persist, &normalized, port_for_cfg).await?;

        let target = ListenerTarget::Pinned {
            backend_url: normalized.clone(),
            cookie_prefix: backend_cookie_prefix_with_salt(&core.cookie_salt, &normalized),
        };

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let state = ListenerState {
            core: Arc::clone(core),
            listen_port: addr.port(),
            target,
            cancel_rx,
        };

        let app = app_router(state);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        core.shutdown_senders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(listener_key.clone(), shutdown_tx);
        core.listener_cancels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(listener_key.clone(), cancel_tx.clone());

        let task = tokio::spawn(async move {
            let listener = tcp.tap_io(|stream| {
                let _ = stream.set_nodelay(true);
            });
            let server = axum::serve(listener, app).with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            });
            if let Err(err) = server.await {
                eprintln!("[PocketRisu Desktop] Bridge server error: {err}");
            }
        });

        listeners.insert(
            listener_key.clone(),
            ManagedListener {
                addr,
                origin: origin.clone(),
                cancel_tx,
                task,
            },
        );
        (addr, origin)
    };

    // Tear down any superseded non-active app listeners before releasing the lock.
    let stale_keys: Vec<String> = listeners
        .keys()
        .filter(|k| *k != &listener_key)
        .cloned()
        .collect();
    let mut stale_entries = Vec::new();
    for k in stale_keys {
        if let Some(entry) = listeners.remove(&k) {
            core.listener_cancels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&k);
            let _ = entry.cancel_tx.send(true);
            if let Some(tx) = core
                .shutdown_senders
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&k)
            {
                let _ = tx.send(());
            }
            stale_entries.push(entry);
        }
    }

    for entry in stale_entries {
        let mut handle = entry.task;
        if tokio::time::timeout(Duration::from_millis(100), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
            let _ = handle.await;
        }
    }

    if let Ok(mut active) = core.active.write() {
        active.backend_url = normalized;
        active.source = source;
        active.origin = origin.clone();
        active.port = addr.port();
    }

    if let Some(ref addr_file) = core.addr_file {
        let addr_file_owned = addr_file.clone();
        let origin_owned = origin.clone();
        let _ = tokio::task::spawn_blocking(move || {
            write_addr_file_atomic(&addr_file_owned, &origin_owned)
        })
        .await;
    }

    Ok((addr, origin))
}

fn write_addr_file_atomic(addr_file: &Path, origin: &str) -> std::io::Result<()> {
    if let Some(parent) = addr_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = addr_file
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("bridge-addr");
    let tmp_name = format!(
        "{file_name}.tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    );
    let tmp_path = match addr_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(format!("{origin}\n").as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, addr_file) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

impl ListenerState {
    fn resolve_target(&self) -> (String, String) {
        match &self.target {
            ListenerTarget::Pinned {
                backend_url,
                cookie_prefix,
            } => (backend_url.clone(), cookie_prefix.clone()),
        }
    }
}

pub fn is_backend_path(path: &str) -> bool {
    matches_segment(path, "/api")
        || matches_segment(path, "/proxy")
        || matches_segment(path, "/proxy2")
        || matches_segment(path, "/hub-proxy")
        || matches_segment(path, "/proxy-stream-jobs")
}

fn matches_segment(path: &str, prefix: &str) -> bool {
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

pub fn is_remote_insecure_http(backend_url: &str) -> bool {
    let Ok(parsed) = Url::parse(backend_url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(host)) => !host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => !ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => !ip.is_loopback(),
        None => false,
    }
}

pub fn inject_client_globals(html: &str, backend_insecure: bool, is_android: bool) -> String {
    let android_global = if is_android {
        " globalThis.__POCKETRISU_ANDROID__ = true;"
    } else {
        ""
    };
    let snippet = format!(
        "<script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true; globalThis.__POCKETRISU_DESKTOP_BACKEND_INSECURE__ = {backend_insecure};{android_global}</script>"
    );

    let lower = html.to_ascii_lowercase();
    if let Some(head_start) = lower.find("<head") {
        if let Some(rel_close) = lower[head_start..].find('>') {
            let insert_at = head_start + rel_close + 1;
            let mut out = String::with_capacity(html.len() + snippet.len());
            out.push_str(&html[..insert_at]);
            out.push_str(&snippet);
            out.push_str(&html[insert_at..]);
            return out;
        }
    }

    format!("{snippet}{html}")
}

pub fn inject_desktop_globals(html: &str, backend_insecure: bool) -> String {
    inject_client_globals(html, backend_insecure, cfg!(target_os = "android"))
}

fn extract_backend_base_path(target_base: &str) -> String {
    Url::parse(target_base)
        .ok()
        .map(|u| u.path().trim_end_matches('/').to_string())
        .unwrap_or_default()
}

/// Rewrites an upstream `Set-Cookie` header for the loopback bridge:
/// - Returns `None` for malformed pairs (missing `=` or empty name) so they are dropped.
/// - Namespaces the cookie name with the backend-specific `cookie_prefix` so cookies from
///   different self-hosted backends cannot leak across ports on `127.0.0.1` (RFC 6265 scopes
///   cookies by host, not port).
/// - Strips `Secure` and `Domain=...`, downgrades `SameSite=None` to `SameSite=Lax`, and strips
///   any upstream backend subpath prefix from `Path=...` so cookies work cleanly on loopback `/`.
pub fn rewrite_set_cookie_for_backend(
    raw: &str,
    cookie_prefix: &str,
    backend_base_path: &str,
) -> Option<String> {
    let normalized_base_path = backend_base_path.trim_end_matches('/');
    let mut parts = raw.split(';');
    let first = parts.next()?;
    let trimmed_first = first.trim();
    let (name, val) = trimmed_first.split_once('=')?;
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return None;
    }
    let namespaced_pair = format!("{cookie_prefix}{clean_name}={val}");

    let mut out = vec![namespaced_pair];
    for attr in parts {
        let trimmed = attr.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("secure") || trimmed.eq_ignore_ascii_case("partitioned") {
            continue;
        }
        if let Some((attr_name, attr_val)) = trimmed.split_once('=') {
            let attr_name_lower = attr_name.trim().to_ascii_lowercase();
            let attr_val_trimmed = attr_val.trim();
            match attr_name_lower.as_str() {
                "domain" => continue,
                "samesite" if attr_val_trimmed.eq_ignore_ascii_case("none") => {
                    out.push("SameSite=Lax".to_string());
                    continue;
                }
                "path" if !normalized_base_path.is_empty() => {
                    if attr_val_trimmed == normalized_base_path {
                        out.push("Path=/".to_string());
                        continue;
                    }
                    let prefix_with_slash = format!("{normalized_base_path}/");
                    if let Some(rest) = attr_val_trimmed.strip_prefix(&prefix_with_slash) {
                        let sub = rest.trim_start_matches('/');
                        if sub.is_empty() {
                            out.push("Path=/".to_string());
                        } else {
                            out.push(format!("Path=/{sub}"));
                        }
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(trimmed.to_string());
    }
    Some(out.join("; "))
}

/// Strips PocketRisu Desktop namespaced cookies (`__pr_*`) when forwarding to non-backend
/// targets such as the local Vite dev server.
pub fn strip_desktop_namespaced_cookies(raw_cookie_header: &str) -> Option<String> {
    let mut kept = Vec::new();
    for pair in raw_cookie_header.split(';') {
        let trimmed = pair.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name, val)) = trimmed.split_once('=') else {
            continue;
        };
        let clean_name = name.trim();
        if !clean_name.starts_with("__pr_") {
            kept.push(format!("{clean_name}={val}"));
        }
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("; "))
    }
}

/// Filters an incoming `Cookie` header from the WebView so ONLY cookies belonging to the
/// target backend's namespace (`cookie_prefix`) are unwrapped and forwarded upstream.
/// Cookies belonging to any other backend (or unprefixed cookies) are dropped.
pub fn filter_request_cookies_for_backend(
    raw_cookie_header: &str,
    cookie_prefix: &str,
) -> Option<String> {
    let mut forwarded = Vec::new();
    for pair in raw_cookie_header.split(';') {
        let trimmed = pair.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name, val)) = trimmed.split_once('=') else {
            continue;
        };
        let clean_name = name.trim();
        if let Some(original_name) = clean_name.strip_prefix(cookie_prefix) {
            if !original_name.is_empty() {
                forwarded.push(format!("{original_name}={val}"));
            }
        }
    }
    if forwarded.is_empty() {
        None
    } else {
        Some(forwarded.join("; "))
    }
}

fn is_loopback_host(headers: &HeaderMap, expected_port: u16) -> bool {
    let Some(host_val) = headers.get(header::HOST) else {
        return false;
    };
    let Ok(host) = host_val.to_str() else {
        return false;
    };
    let expected_ip = format!("127.0.0.1:{expected_port}");
    let expected_localhost = format!("localhost:{expected_port}");
    host.eq_ignore_ascii_case(&expected_ip)
        || host.eq_ignore_ascii_case(&expected_localhost)
        || (expected_port == 80
            && (host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost")))
}

fn collapse_leading_slashes(path: &str) -> String {
    let trimmed = path.trim_start_matches(['/', '\\']);
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn rewrite_backend_redirect_location(
    loc: &str,
    target_base: &str,
    base_path: &str,
) -> Option<String> {
    let raw = loc.trim();
    let normalized_base_path = base_path.trim_end_matches('/');

    if let Ok(parsed) = Url::parse(raw) {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let target_url = Url::parse(target_base.trim_end_matches('/')).ok()?;
        if parsed.origin() != target_url.origin()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return None;
        }
        let mut rebuilt = parsed.path().to_string();
        if let Some(q) = parsed.query() {
            rebuilt.push('?');
            rebuilt.push_str(q);
        }
        if let Some(f) = parsed.fragment() {
            rebuilt.push('#');
            rebuilt.push_str(f);
        }
        if normalized_base_path.is_empty() {
            return Some(collapse_leading_slashes(&rebuilt));
        }
        if let Some(rest) = rebuilt.strip_prefix(normalized_base_path) {
            if rest.is_empty() {
                return Some("/".to_string());
            }
            if rest.starts_with('/') {
                return Some(collapse_leading_slashes(rest));
            }
            if rest.starts_with('?') || rest.starts_with('#') {
                return Some(format!("/{rest}"));
            }
        }
        return None;
    }

    if !normalized_base_path.is_empty() {
        if let Some(rest) = raw.strip_prefix(normalized_base_path) {
            if rest.is_empty() {
                return Some("/".to_string());
            }
            if rest.starts_with('/') || rest.starts_with('\\') {
                return Some(collapse_leading_slashes(rest));
            }
            if rest.starts_with('?') || rest.starts_with('#') {
                return Some(format!("/{rest}"));
            }
        }
    }

    None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

fn verify_same_origin_headers(
    headers: &HeaderMap,
    listen_port: u16,
    context: &str,
) -> Result<(), Response> {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            format!("Missing Origin header on {context} request"),
        ));
    };

    let expected_origin = format!("http://127.0.0.1:{listen_port}");
    let expected_localhost = format!("http://localhost:{listen_port}");
    if !origin.eq_ignore_ascii_case(&expected_origin)
        && !origin.eq_ignore_ascii_case(&expected_localhost)
    {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            format!("Cross-origin {context} request rejected"),
        ));
    }

    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if site != "same-origin" {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                format!("Cross-site {context} request rejected"),
            ));
        }
    }

    if let Some(mode) = headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) {
        if mode.eq_ignore_ascii_case("navigate") {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                format!("Navigation {context} request rejected"),
            ));
        }
    }

    Ok(())
}

fn is_allowed_loopback_origin(origin: &str, listen_port: u16) -> bool {
    let expected_origin = format!("http://127.0.0.1:{listen_port}");
    let expected_localhost = format!("http://localhost:{listen_port}");
    origin.eq_ignore_ascii_case(&expected_origin)
        || origin.eq_ignore_ascii_case(&expected_localhost)
}

fn verify_setup_page_isolation(headers: &HeaderMap) -> Result<(), Response> {
    if !is_top_level_document_navigation(headers) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Top-level navigation required",
        ));
    }
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !site.eq_ignore_ascii_case("same-origin")
            && !site.eq_ignore_ascii_case("same-site")
            && !site.eq_ignore_ascii_case("none")
        {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Cross-site setup navigation rejected",
            ));
        }
    }
    Ok(())
}

fn verify_desktop_status_headers(headers: &HeaderMap, listen_port: u16) -> Result<(), Response> {
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !is_allowed_loopback_origin(origin, listen_port) {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Cross-origin desktop status request rejected",
            ));
        }
    }
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !site.eq_ignore_ascii_case("same-origin") {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Cross-site desktop status request rejected",
            ));
        }
    }
    Ok(())
}

fn verify_app_browser_isolation(
    headers: &HeaderMap,
    listen_port: u16,
    allow_same_site_navigation: bool,
    require_origin: bool,
) -> Result<(), Response> {
    match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(origin) => {
            if !is_allowed_loopback_origin(origin, listen_port) {
                return Err(json_error(
                    StatusCode::FORBIDDEN,
                    "Cross-origin request rejected",
                ));
            }
        }
        None if require_origin => {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Missing Origin header on backend mutation request",
            ));
        }
        None => {}
    }
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        let allowed = site.eq_ignore_ascii_case("same-origin")
            || site.eq_ignore_ascii_case("none")
            || (allow_same_site_navigation
                && site.eq_ignore_ascii_case("same-site")
                && is_top_level_document_navigation(headers));
        if !allowed {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "Cross-site or cross-port loopback request rejected",
            ));
        }
    }
    Ok(())
}

fn verify_desktop_mutation(state: &ControlState, headers: &HeaderMap) -> Result<(), Response> {
    if !is_loopback_host(headers, state.listen_port) {
        return Err(json_error(StatusCode::FORBIDDEN, "Invalid Host header"));
    }

    let provided_token = headers
        .get(DESKTOP_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(
        provided_token.as_bytes(),
        state.core.desktop_token.as_bytes(),
    ) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Missing or invalid desktop token",
        ));
    }

    verify_same_origin_headers(headers, state.listen_port, "desktop control")
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    let mut res = (
        status,
        Json(ErrorResponse {
            error: message.into(),
        }),
    )
        .into_response();
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

fn json_no_store<T: Serialize>(payload: T) -> Response {
    let mut res = Json(payload).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

async fn handle_setup_page(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }
    if let Err(resp) = verify_setup_page_isolation(&headers) {
        return resp;
    }

    let csp_nonce = Uuid::new_v4().simple().to_string();
    let html = render_setup_page(&state.core.app_version, &csp_nonce);
    let csp_value = setup_page_csp(&csp_nonce);
    let mut res = Html(html).into_response();
    let res_headers = res.headers_mut();
    res_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res_headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    res_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res_headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if let Ok(hv) = HeaderValue::from_str(&csp_value) {
        res_headers.insert(header::CONTENT_SECURITY_POLICY, hv);
    }
    res
}

async fn handle_desktop_status(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if !is_loopback_host(&headers, state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }
    if let Err(resp) = verify_desktop_status_headers(&headers, state.listen_port) {
        return resp;
    }

    let active = state
        .core
        .active
        .read()
        .map(|a| a.clone())
        .unwrap_or(ActiveSelection {
            backend_url: String::new(),
            source: ConfigSource::Default,
            origin: String::new(),
            port: 0,
        });
    let probe = probe_backend(&state.core.probe_client, &active.backend_url).await;

    json_no_store(DesktopStatusResponse {
        backend_url: active.backend_url,
        source: active.source,
        app_version: state.core.app_version.clone(),
        target_origin: active.origin,
        env_override_error: state.core.env_override_error.clone(),
        probe,
    })
}

async fn handle_desktop_probe(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Json(payload): Json<BackendUrlPayload>,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let normalized = match validate_and_normalize_backend_url(&payload.backend_url) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let probe = probe_backend(&state.core.probe_client, &normalized).await;
    json_no_store(ProbePayloadResponse {
        backend_url: normalized,
        probe,
    })
}

async fn handle_desktop_config(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Json(payload): Json<BackendUrlPayload>,
) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let normalized = match validate_and_normalize_backend_url(&payload.backend_url) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let (_addr, target_origin) = match switch_backend_listener(
        &state.core,
        &normalized,
        ConfigSource::Saved,
        SwitchPersist::SaveConfig,
    )
    .await
    {
        Ok(pair) => pair,
        Err(SwitchError::Conflict(err)) => return json_error(StatusCode::CONFLICT, err),
        Err(SwitchError::Storage(err)) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err)
        }
    };

    let probe = probe_backend(&state.core.probe_client, &normalized).await;
    json_no_store(DesktopStatusResponse {
        backend_url: normalized,
        source: ConfigSource::Saved,
        app_version: state.core.app_version.clone(),
        target_origin,
        env_override_error: state.core.env_override_error.clone(),
        probe,
    })
}

async fn handle_desktop_reset(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_desktop_mutation(&state, &headers) {
        return resp;
    }

    let (fallback_url, fallback_source) = match state
        .core
        .env_backend_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|raw| validate_and_normalize_backend_url(raw).ok())
    {
        Some(url) => (url, ConfigSource::Env),
        None => (DEFAULT_BACKEND_URL.to_string(), ConfigSource::Default),
    };

    let (_addr, target_origin) = match switch_backend_listener(
        &state.core,
        &fallback_url,
        fallback_source,
        SwitchPersist::ClearSavedConfig,
    )
    .await
    {
        Ok(pair) => pair,
        Err(SwitchError::Conflict(err)) => return json_error(StatusCode::CONFLICT, err),
        Err(SwitchError::Storage(err)) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, err)
        }
    };

    let probe = probe_backend(&state.core.probe_client, &fallback_url).await;
    json_no_store(DesktopStatusResponse {
        backend_url: fallback_url,
        source: fallback_source,
        app_version: state.core.app_version.clone(),
        target_origin,
        env_override_error: state.core.env_override_error.clone(),
        probe,
    })
}

fn is_top_level_document_navigation(headers: &HeaderMap) -> bool {
    if let Some(mode) = headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) {
        if !mode.eq_ignore_ascii_case("navigate") {
            return false;
        }
    }
    if let Some(dest) = headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok()) {
        if !dest.eq_ignore_ascii_case("document") {
            return false;
        }
    }
    true
}

fn percent_encode_rfc5987(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        let is_attr_char = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if is_attr_char {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(
                char::from_digit(u32::from(byte >> 4), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit(u32::from(byte & 0x0f), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
        }
    }
    out
}

fn format_content_disposition_attachment(filename: &str) -> String {
    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\' && c != ';' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii_fallback = if ascii_fallback.trim().is_empty() {
        "download.bin".to_string()
    } else {
        ascii_fallback
    };
    let encoded = percent_encode_rfc5987(filename);
    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

fn spawn_remove_file(path: PathBuf) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || {
            let _ = std::fs::remove_file(path);
        });
    } else {
        let _ = std::fs::remove_file(path);
    }
}

async fn cleanup_staged_files(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        for path in paths {
            let _ = std::fs::remove_file(path);
        }
    })
    .await;
}

fn purge_expired_staged_downloads(store: &mut StagedDownloadStore) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let active_paths = &store.active_paths;
    store.entries.retain(|_, item| {
        if item.created_at.elapsed() <= STAGED_DOWNLOAD_TTL {
            true
        } else {
            if !active_paths.contains_key(&item.file_path) {
                removed.push(item.file_path.clone());
            }
            false
        }
    });
    removed
}

async fn sweep_staged_downloads(core: &Arc<SharedBridgeCore>) {
    let staged_dir = core.staged_dir.clone();
    let disk_paths: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
        let Ok(rd) = std::fs::read_dir(&staged_dir) else {
            return Vec::new();
        };
        rd.flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.path())
            .collect()
    })
    .await
    .unwrap_or_default();

    let to_remove: Vec<PathBuf> = {
        let mut store = core
            .staged_downloads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut evicted = purge_expired_staged_downloads(&mut store);
        for path in disk_paths {
            let active = store.active_paths.contains_key(&path);
            let tracked = store.entries.values().any(|entry| entry.file_path == path);
            if !active && !tracked && !evicted.contains(&path) {
                evicted.push(path);
            }
        }
        evicted
    };
    cleanup_staged_files(to_remove).await;
}

struct UploadByteReservation {
    core: Arc<SharedBridgeCore>,
    bytes: u64,
}

impl Drop for UploadByteReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let mut store = self
                .core
                .staged_downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            store.reserved_bytes = store.reserved_bytes.saturating_sub(self.bytes);
        }
    }
}

struct StagedPathGuard {
    core: Arc<SharedBridgeCore>,
    file_path: Option<PathBuf>,
}

impl StagedPathGuard {
    fn acquire(core: &Arc<SharedBridgeCore>, path: PathBuf) -> Self {
        {
            let mut store = core
                .staged_downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *store.active_paths.entry(path.clone()).or_insert(0) += 1;
        }
        Self {
            core: Arc::clone(core),
            file_path: Some(path),
        }
    }

    fn acquire_locked(
        core: &Arc<SharedBridgeCore>,
        store: &mut StagedDownloadStore,
        path: PathBuf,
    ) -> Self {
        *store.active_paths.entry(path.clone()).or_insert(0) += 1;
        Self {
            core: Arc::clone(core),
            file_path: Some(path),
        }
    }

    fn release_locked(&mut self, store: &mut StagedDownloadStore) {
        if let Some(path) = self.file_path.take() {
            if let Some(count) = store.active_paths.get_mut(&path) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    store.active_paths.remove(&path);
                }
            }
        }
    }
}

impl Drop for StagedPathGuard {
    fn drop(&mut self) {
        let Some(path) = self.file_path.take() else { return };
        let should_delete = {
            let mut store = self
                .core
                .staged_downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(count) = store.active_paths.get_mut(&path) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    store.active_paths.remove(&path);
                }
            }
            !store.active_paths.contains_key(&path)
                && !store.entries.values().any(|entry| entry.file_path == path)
        };
        if should_delete {
            spawn_remove_file(path);
        }
    }
}

struct DownloadStreamState {
    // Field order guarantees `file` closes BEFORE `_cleanup` unlinks it.
    file: tokio::fs::File,
    buf: Vec<u8>,
    _cleanup: Option<StagedPathGuard>,
}

async fn ensure_private_staged_dir(staged_dir: &Path) -> std::io::Result<()> {
    let dir = staged_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir)?;
            let meta = std::fs::symlink_metadata(&dir)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "staged download directory is not a regular directory",
                ));
            }
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(&dir)
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn create_private_staged_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    opts.open(path).await
}

async fn handle_stage_client_download(state: ListenerState, req: Request) -> Response {
    if let Err(resp) =
        verify_same_origin_headers(req.headers(), state.listen_port, "client download")
    {
        return resp;
    }

    if let Some(len) = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        if len > MAX_STAGED_DOWNLOAD_BYTES {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Download payload exceeds size limit",
            );
        }
    }

    let raw_filename = req
        .headers()
        .get("x-download-filename")
        .and_then(|v| v.to_str().ok())
        .map(|raw| percent_decode_utf8(raw).unwrap_or_else(|| raw.to_string()))
        .unwrap_or_else(|| "download.bin".to_string());
    let filename = crate::sanitize_download_filename(&raw_filename);

    let id = Uuid::new_v4().simple().to_string();
    let staged_dir = state.core.staged_dir.clone();
    if ensure_private_staged_dir(&staged_dir).await.is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create download staging directory",
        );
    }
    let file_path = staged_dir.join(&id);
    let mut temp_guard = StagedPathGuard::acquire(&state.core, file_path.clone());
    let mut file = match create_private_staged_file(&file_path).await {
        Ok(f) => f,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to allocate staged download file",
            );
        }
    };

    let mut reservation = UploadByteReservation {
        core: Arc::clone(&state.core),
        bytes: 0,
    };
    let mut written: u64 = 0;
    let mut data_stream = req.into_body().into_data_stream();
    while let Some(chunk_res) = data_stream.next().await {
        let Ok(chunk) = chunk_res else {
            return json_error(StatusCode::BAD_REQUEST, "Download upload stream failed");
        };
        let chunk_len = chunk.len() as u64;
        if chunk_len == 0 {
            continue;
        }
        if written.saturating_add(chunk_len) > MAX_STAGED_DOWNLOAD_BYTES {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Download payload exceeds size limit",
            );
        }
        let (reserved_ok, evicted_paths) = {
            let mut store = state
                .core
                .staged_downloads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut evicted = purge_expired_staged_downloads(&mut store);
            let mut completed_bytes: u64 = store.entries.values().map(|v| v.size).sum();
            while completed_bytes
                .saturating_add(store.reserved_bytes)
                .saturating_add(chunk_len)
                > MAX_TOTAL_STAGED_BYTES
                && !store.entries.is_empty()
            {
                let Some(oldest_key) = store
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.created_at)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(old_entry) = store.entries.remove(&oldest_key) {
                    completed_bytes = completed_bytes.saturating_sub(old_entry.size);
                    if !store.active_paths.contains_key(&old_entry.file_path) {
                        evicted.push(old_entry.file_path);
                    }
                }
            }
            let fits = completed_bytes
                .saturating_add(store.reserved_bytes)
                .saturating_add(chunk_len)
                <= MAX_TOTAL_STAGED_BYTES;
            if fits {
                store.reserved_bytes = store.reserved_bytes.saturating_add(chunk_len);
                reservation.bytes = reservation.bytes.saturating_add(chunk_len);
            }
            (fits, evicted)
        };
        cleanup_staged_files(evicted_paths).await;
        if !reserved_ok {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Total staged downloads exceed capacity",
            );
        }
        if file.write_all(&chunk).await.is_err() {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed writing staged download payload",
            );
        }
        written = written.saturating_add(chunk_len);
    }

    if file.flush().await.is_err() {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed flushing staged download payload",
        );
    }
    drop(file);

    let evicted_paths = {
        let mut store = state
            .core
            .staged_downloads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut evicted = purge_expired_staged_downloads(&mut store);
        while store.entries.len() >= MAX_STAGED_DOWNLOADS && !store.entries.is_empty() {
            let Some(oldest_key) = store
                .entries
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(old_entry) = store.entries.remove(&oldest_key) {
                if !store.active_paths.contains_key(&old_entry.file_path) {
                    evicted.push(old_entry.file_path);
                }
            }
        }
        store.reserved_bytes = store.reserved_bytes.saturating_sub(reservation.bytes);
        reservation.bytes = 0;
        store.entries.insert(
            id.clone(),
            StagedDownload {
                filename: filename.clone(),
                file_path,
                size: written,
                created_at: std::time::Instant::now(),
                nav_probed: false,
            },
        );
        temp_guard.release_locked(&mut store);
        evicted
    };
    cleanup_staged_files(evicted_paths).await;

    json_no_store(serde_json::json!({
        "url": format!("/__client/download/{id}"),
        "filename": filename,
    }))
}

async fn handle_fetch_staged_download(
    state: ListenerState,
    id: &str,
    headers: &HeaderMap,
    is_head: bool,
) -> Response {
    if id.is_empty() || id.contains('/') || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let consume_now = headers
        .get("x-pocketrisu-consume")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let is_nav_probe = !is_head
        && !consume_now
        && headers
            .get("sec-fetch-mode")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.eq_ignore_ascii_case("navigate"))
            .unwrap_or(false);

    let (entry, reader_guard, expired_paths) = {
        let mut store = state
            .core
            .staged_downloads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let expired = purge_expired_staged_downloads(&mut store);
        if is_head {
            (store.entries.get(id).cloned(), None, expired)
        } else {
            let picked = if is_nav_probe {
                match store.entries.get_mut(id) {
                    Some(item) if !item.nav_probed => {
                        item.nav_probed = true;
                        item.created_at = std::time::Instant::now();
                        Some(item.clone())
                    }
                    Some(_) => store.entries.remove(id),
                    None => None,
                }
            } else {
                store.entries.remove(id)
            };
            let guard = picked
                .as_ref()
                .map(|item| StagedPathGuard::acquire_locked(&state.core, &mut store, item.file_path.clone()));
            (picked, guard, expired)
        }
    };
    cleanup_staged_files(expired_paths).await;

    let Some(entry) = entry else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let disposition = format_content_disposition_attachment(&entry.filename);
    if is_head {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_DISPOSITION, disposition)
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CONTENT_LENGTH, entry.size)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let file = match tokio::fs::File::open(&entry.file_path).await {
        Ok(f) => f,
        Err(_) => {
            drop(reader_guard);
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let stream_state = DownloadStreamState {
        file,
        buf: vec![0u8; STAGED_STREAM_CHUNK_BYTES],
        _cleanup: reader_guard,
    };
    let body_stream = futures_util::stream::unfold(stream_state, |mut st| async move {
        match st.file.read(&mut st.buf).await {
            Ok(0) => None,
            Ok(n) => Some((Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&st.buf[..n])), st)),
            Err(err) => Some((Err(err), st)),
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_LENGTH, entry.size)
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_fallback(State(state): State<ListenerState>, req: Request) -> Response {
    if !is_loopback_host(req.headers(), state.listen_port) {
        return json_error(StatusCode::FORBIDDEN, "Invalid Host header");
    }

    let path = req.uri().path().to_string();
    if matches_segment(&path, "/__desktop") {
        return StatusCode::NOT_FOUND.into_response();
    }

    if path == "/__client/download" && *req.method() == Method::POST {
        return handle_stage_client_download(state, req).await;
    }
    if let Some(id) = path.strip_prefix("/__client/download/") {
        if matches!(*req.method(), Method::GET | Method::HEAD) {
            if let Err(resp) = verify_app_browser_isolation(req.headers(), state.listen_port, false, false)
            {
                return resp;
            }
            return handle_fetch_staged_download(
                state,
                id,
                req.headers(),
                *req.method() == Method::HEAD,
            )
            .await;
        }
    }
    if matches_segment(&path, "/__client") {
        return StatusCode::NOT_FOUND.into_response();
    }

    let is_ws = is_websocket_upgrade(req.headers());
    let is_root_document = !is_ws
        && matches!(*req.method(), Method::GET | Method::HEAD)
        && normalize_asset_path(&path).is_some_and(|p| p.eq_ignore_ascii_case("index.html"));
    let open_setup = is_root_document
        && req
            .uri()
            .query()
            .map(|q| q.split('&').any(|pair| pair == "open_setup=1"))
            .unwrap_or(false);
    let require_origin = is_backend_path(&path)
        && !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);

    if let Err(resp) = verify_app_browser_isolation(
        req.headers(),
        state.listen_port,
        is_root_document && !open_setup,
        require_origin,
    ) {
        return resp;
    }

    if is_ws {
        return handle_websocket_proxy(state, req).await;
    }

    if is_backend_path(&path) {
        let (target_base, cookie_prefix) = state.resolve_target();
        return proxy_http_request(
            &state.core.proxy_client,
            &target_base,
            req,
            Some(&cookie_prefix),
            state.listen_port,
            state.core.control_port,
            Some(state.cancel_rx.clone()),
        )
        .await;
    }

    if is_root_document {
        if open_setup {
            if !is_top_level_document_navigation(req.headers()) {
                return json_error(StatusCode::FORBIDDEN, "Top-level navigation required");
            }
            let setup_url = format!("{}/__desktop/setup", state.core.control_origin);
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, setup_url)
                .header(header::CACHE_CONTROL, "no-store")
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::FOUND.into_response());
        }

        let force_app = req
            .uri()
            .query()
            .map(|q| q.split('&').any(|pair| pair == "force_app=1"))
            .unwrap_or(false);

        if !force_app {
            let (target_base, _) = state.resolve_target();
            let probe = probe_backend(&state.core.probe_client, &target_base).await;
            if !probe.is_compatible() {
                if *req.method() != Method::GET || !is_top_level_document_navigation(req.headers()) {
                    return json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "PocketRisu backend is not ready",
                    );
                }
                let setup_url = format!("{}/__desktop/setup", state.core.control_origin);
                return Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, setup_url)
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::FOUND.into_response());
            }
        }
    }

    serve_frontend(&state, req, is_root_document).await
}

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false)
}

async fn handle_websocket_proxy(state: ListenerState, req: Request) -> Response {
    if req.headers().contains_key(BRIDGE_HOP_HEADER) {
        return json_error(StatusCode::LOOP_DETECTED, "Self-proxy loop detected");
    }

    let path = req.uri().path().to_string();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    let is_backend_ws = is_backend_path(&path);
    let (upstream_http_base, cookie_prefix) = if is_backend_ws {
        let (url, prefix) = state.resolve_target();
        (url, Some(prefix))
    } else {
        match &state.core.asset_source {
            AssetSource::ViteDevProxy { dev_url } => (dev_url.clone(), None),
            _ => {
                return json_error(
                    StatusCode::NOT_FOUND,
                    "WebSocket endpoint is only available for backend or dev HMR routes",
                );
            }
        }
    };

    if is_self_proxy_target(
        &upstream_http_base,
        state.listen_port,
        state.core.control_port,
    ) {
        return json_error(
            StatusCode::LOOP_DETECTED,
            "Target backend port matches local bridge listener",
        );
    }

    let upstream_ws_url = match build_ws_target_url(&upstream_http_base, &path_and_query, is_backend_ws) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let combined_raw_cookie: Vec<&str> = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let forwarded_cookie = if combined_raw_cookie.is_empty() {
        None
    } else {
        let joined = combined_raw_cookie.join("; ");
        match &cookie_prefix {
            Some(prefix) => filter_request_cookies_for_backend(&joined, prefix),
            None => strip_desktop_namespaced_cookies(&joined),
        }
    };
    let forwarded_auth = req
        .headers()
        .get("risu-auth")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let forwarded_session_id = req
        .headers()
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let forwarded_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|raw| {
            if cookie_prefix.is_some() {
                if let Some(origin) = backend_origin_string(&upstream_http_base) {
                    return rewrite_loopback_origin_header(raw, state.listen_port, &origin)
                        .unwrap_or_else(|| raw.to_string());
                }
            }
            raw.to_string()
        });
    let protocols: Vec<String> = req
        .headers()
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut ws_upgrade = match WebSocketUpgrade::from_request(req, &state).await {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };

    let is_wss = upstream_ws_url.starts_with("wss://");
    let mut upstream_req = match upstream_ws_url.into_client_request() {
        Ok(r) => r,
        Err(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Invalid upstream WebSocket request: {err}"),
            );
        }
    };

    if let Some(cookie) = forwarded_cookie {
        if let Ok(val) = cookie.parse() {
            upstream_req.headers_mut().insert("cookie", val);
        }
    }
    if let Some(auth) = forwarded_auth {
        if let Ok(val) = auth.parse() {
            upstream_req.headers_mut().insert("risu-auth", val);
        }
    }
    if let Some(session_id) = forwarded_session_id {
        if let Ok(val) = session_id.parse() {
            upstream_req.headers_mut().insert("x-session-id", val);
        }
    }
    if let Some(origin) = forwarded_origin {
        if let Ok(val) = origin.parse() {
            upstream_req.headers_mut().insert("origin", val);
        }
    }
    if !protocols.is_empty() {
        if let Ok(val) = protocols.join(", ").parse() {
            upstream_req
                .headers_mut()
                .insert("sec-websocket-protocol", val);
        }
    }
    if let Ok(val) = "1".parse() {
        upstream_req.headers_mut().insert(BRIDGE_HOP_HEADER, val);
    }

    let connector = if is_wss {
        state.core.ws_connector.clone()
    } else {
        None
    };
    let connect_res = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async_tls_with_config(upstream_req, None, true, connector),
    )
    .await;
    let (upstream_stream, upstream_resp) = match connect_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(TungsteniteError::Http(resp))) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            return json_error(
                status,
                format!("Upstream WebSocket handshake rejected (HTTP {status})"),
            );
        }
        Ok(Err(err)) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to connect upstream WebSocket: {err}"),
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::GATEWAY_TIMEOUT,
                "Timed out connecting to upstream WebSocket",
            );
        }
    };

    if let Some(selected_proto) = upstream_resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ws_upgrade = ws_upgrade.protocols([selected_proto.to_string()]);
    }

    let cancel_rx = state.cancel_rx.clone();
    ws_upgrade.on_upgrade(move |client_socket| async move {
        pump_websockets(client_socket, upstream_stream, cancel_rx).await;
    })
}

fn is_wire_close_code(code: u16) -> bool {
    !matches!(code, 1005 | 1006 | 1015)
}

async fn pump_websockets<S>(
    client_socket: WebSocket,
    upstream_socket: S,
    mut cancel_rx: watch::Receiver<bool>,
) where
    S: futures_util::Stream<Item = Result<TungsteniteMessage, TungsteniteError>>
        + futures_util::Sink<TungsteniteMessage, Error = TungsteniteError>
        + Unpin,
{
    let (mut client_tx, mut client_rx) = client_socket.split();
    let (mut upstream_tx, mut upstream_rx) = upstream_socket.split();

    let client_to_upstream = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumWsMessage::Text(text) => {
                    let bytes: Bytes = text.into();
                    let Ok(utf8) = tokio_tungstenite::tungstenite::Utf8Bytes::try_from(bytes)
                    else {
                        break;
                    };
                    TungsteniteMessage::Text(utf8)
                }
                AxumWsMessage::Binary(bin) => TungsteniteMessage::Binary(bin),
                AxumWsMessage::Ping(payload) => TungsteniteMessage::Ping(payload),
                AxumWsMessage::Pong(payload) => TungsteniteMessage::Pong(payload),
                AxumWsMessage::Close(frame) => {
                    let mapped_frame = frame.and_then(|cf| {
                        is_wire_close_code(cf.code).then(|| TungsteniteCloseFrame {
                            code: CloseCode::from(cf.code),
                            reason: cf.reason.as_str().to_owned().into(),
                        })
                    });
                    let _ = tokio::time::timeout(
                        WS_RELAY_CLOSE_TIMEOUT,
                        upstream_tx.send(TungsteniteMessage::Close(mapped_frame)),
                    )
                    .await;
                    let _ = tokio::time::timeout(WS_RELAY_CLOSE_TIMEOUT, upstream_tx.flush()).await;
                    break;
                }
            };
            if !matches!(
                tokio::time::timeout(WS_RELAY_SEND_TIMEOUT, upstream_tx.send(mapped)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };

    let upstream_to_client = async {
        while let Some(Ok(msg)) = upstream_rx.next().await {
            let mapped = match msg {
                TungsteniteMessage::Text(text) => {
                    let bytes: Bytes = text.into();
                    let Ok(utf8) = axum::extract::ws::Utf8Bytes::try_from(bytes) else {
                        break;
                    };
                    AxumWsMessage::Text(utf8)
                }
                TungsteniteMessage::Binary(bin) => AxumWsMessage::Binary(bin),
                TungsteniteMessage::Ping(payload) => AxumWsMessage::Ping(payload),
                TungsteniteMessage::Pong(payload) => AxumWsMessage::Pong(payload),
                TungsteniteMessage::Close(frame) => {
                    let mapped_frame = frame.and_then(|cf| {
                        let code: u16 = cf.code.into();
                        is_wire_close_code(code).then(|| AxumCloseFrame {
                            code,
                            reason: cf.reason.as_str().to_owned().into(),
                        })
                    });
                    let _ = tokio::time::timeout(
                        WS_RELAY_CLOSE_TIMEOUT,
                        client_tx.send(AxumWsMessage::Close(mapped_frame)),
                    )
                    .await;
                    let _ = tokio::time::timeout(WS_RELAY_CLOSE_TIMEOUT, client_tx.flush()).await;
                    break;
                }
                TungsteniteMessage::Frame(_) => continue,
            };
            if !matches!(
                tokio::time::timeout(WS_RELAY_SEND_TIMEOUT, client_tx.send(mapped)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };

    {
        let mut c2u = std::pin::pin!(client_to_upstream);
        let mut u2c = std::pin::pin!(upstream_to_client);
        let mut c2u_first = false;
        let mut u2c_first = false;
        let mut cancelled = *cancel_rx.borrow();
        if !cancelled {
            tokio::select! {
                _ = &mut c2u => { c2u_first = true; }
                _ = &mut u2c => { u2c_first = true; }
                res = cancel_rx.wait_for(|v| *v) => {
                    if res.is_ok() {
                        cancelled = true;
                    }
                }
            }
        }
        if !cancelled {
            let drain_budget = Duration::from_millis(300);
            if c2u_first {
                tokio::select! {
                    _ = tokio::time::timeout(drain_budget, &mut u2c) => {}
                    _ = cancel_rx.wait_for(|v| *v) => {}
                }
            } else if u2c_first {
                tokio::select! {
                    _ = tokio::time::timeout(drain_budget, &mut c2u) => {}
                    _ = cancel_rx.wait_for(|v| *v) => {}
                }
            }
        }
    }
    let _ = tokio::time::timeout(WS_RELAY_CLOSE_TIMEOUT, client_tx.close()).await;
    let _ = tokio::time::timeout(WS_RELAY_CLOSE_TIMEOUT, upstream_tx.close()).await;
}

fn check_subpath_containment(base_path: &str, raw_path: &str) -> Result<String, String> {
    if raw_path.contains('\0')
        || raw_path.contains('\\')
        || raw_path.contains("%2f")
        || raw_path.contains("%2F")
    {
        return Err("Request path contains disallowed characters".to_string());
    }
    let decoded = percent_decode_utf8(raw_path)
        .ok_or_else(|| "Request path contains invalid percent-encoding".to_string())?;
    if decoded.contains('\0') || decoded.contains('\\') {
        return Err("Request path contains disallowed encoded characters".to_string());
    }

    let mut normalized_decoded = String::from("/");
    for (idx, candidate) in [raw_path, decoded.as_str()].into_iter().enumerate() {
        let mut stack: Vec<&str> = Vec::new();
        for segment in candidate.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    if stack.pop().is_none() && !base_path.is_empty() {
                        return Err(format!(
                            "Request path escapes configured backend subpath '{base_path}'"
                        ));
                    }
                }
                other => stack.push(other),
            }
        }
        if idx == 1 && !stack.is_empty() {
            normalized_decoded = format!("/{}", stack.join("/"));
        }
    }

    Ok(normalized_decoded)
}

fn build_scoped_target_url(
    base_url: &str,
    path_and_query: &str,
    websocket: bool,
    require_backend_prefix: bool,
) -> Result<String, String> {
    let base_trimmed = base_url.trim_end_matches('/');
    let mut base_parsed = Url::parse(base_trimmed)
        .map_err(|err| format!("Invalid backend base URL '{base_url}': {err}"))?;
    match (base_parsed.scheme(), websocket) {
        ("http", false) | ("https", false) => {}
        ("http", true) => {
            base_parsed
                .set_scheme("ws")
                .map_err(|_| format!("Failed to convert backend URL scheme to ws: {base_url}"))?;
        }
        ("https", true) => {
            base_parsed
                .set_scheme("wss")
                .map_err(|_| format!("Failed to convert backend URL scheme to wss: {base_url}"))?;
        }
        _ => {
            return Err(format!(
                "Unsupported backend URL scheme{}: {base_url}",
                if websocket { " for WebSocket" } else { "" }
            ));
        }
    }

    if !path_and_query.starts_with('/') {
        return Err("Request path must start with '/'".to_string());
    }
    if path_and_query.contains('#') {
        return Err("Request path must not contain a fragment".to_string());
    }

    let raw_path = match path_and_query.split_once('?') {
        Some((p, _)) => p,
        None => path_and_query,
    };

    let base_path = base_parsed.path().trim_end_matches('/');
    let normalized_decoded = check_subpath_containment(base_path, raw_path)?;

    let effective_base = base_parsed.as_str().trim_end_matches('/');
    let joined = format!("{effective_base}{path_and_query}");
    let target = Url::parse(&joined).map_err(|err| {
        format!(
            "Failed to construct upstream{} URL '{joined}': {err}",
            if websocket { " WebSocket" } else { "" }
        )
    })?;

    if target.origin() != base_parsed.origin()
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return Err("Request path escapes configured backend origin".to_string());
    }

    if !base_path.is_empty() && !matches_segment(target.path(), base_path) {
        return Err(format!(
            "Request path escapes configured backend subpath '{base_path}'"
        ));
    }

    if require_backend_prefix {
        let rel_path = if base_path.is_empty() {
            target.path()
        } else {
            target.path().strip_prefix(base_path).unwrap_or("")
        };
        if !is_backend_path(rel_path) || !is_backend_path(&normalized_decoded) {
            return Err("Request path escapes allowed backend route prefix".to_string());
        }
    }

    Ok(target.to_string())
}

fn build_http_target_url(
    base_url: &str,
    uri: &Uri,
    require_backend_prefix: bool,
) -> Result<String, String> {
    let path_and_query = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    build_scoped_target_url(base_url, path_and_query, false, require_backend_prefix)
}

fn build_ws_target_url(
    base_url: &str,
    path_and_query: &str,
    require_backend_prefix: bool,
) -> Result<String, String> {
    build_scoped_target_url(base_url, path_and_query, true, require_backend_prefix)
}

fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str().to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
    )
}

fn extract_connection_tokens(headers: &HeaderMap) -> HashSet<String> {
    let mut tokens = HashSet::new();
    for val in headers.get_all(header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                let clean = token.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    tokens.insert(clean);
                }
            }
        }
    }
    tokens
}

fn backend_origin_string(target_base: &str) -> Option<String> {
    let parsed = Url::parse(target_base).ok()?;
    Some(parsed.origin().ascii_serialization())
}

fn rewrite_loopback_origin_header(
    raw: &str,
    listen_port: u16,
    target_origin: &str,
) -> Option<String> {
    let expected_ip = format!("http://127.0.0.1:{listen_port}");
    let expected_localhost = format!("http://localhost:{listen_port}");
    for prefix in [&expected_ip, &expected_localhost] {
        if raw.len() >= prefix.len() && raw[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let rest = &raw[prefix.len()..];
            if rest.is_empty()
                || rest.starts_with('/')
                || rest.starts_with('?')
                || rest.starts_with('#')
            {
                return Some(format!("{target_origin}{rest}"));
            }
        }
    }
    None
}

/// True when `loc` (a relative reference) resolves, per the WHATWG URL
/// parser the WebView uses, to this bridge's own loopback origin.
fn is_same_origin_relative_redirect(loc: &str, listen_port: u16) -> bool {
    let Ok(base) = Url::parse(&format!("http://127.0.0.1:{listen_port}/")) else {
        return false;
    };
    base.join(loc).map(|resolved| resolved.origin() == base.origin()).unwrap_or(false)
}

fn is_disallowed_external_redirect(parsed: &Url) -> bool {
    if !matches!(parsed.scheme(), "http" | "https") {
        return true;
    }
    match parsed.host() {
        Some(url::Host::Domain(d)) => {
            let trimmed = d.trim_end_matches('.');
            trimmed.eq_ignore_ascii_case("localhost")
                || (trimmed.len() > ".localhost".len()
                    && trimmed[trimmed.len() - ".localhost".len()..].eq_ignore_ascii_case(".localhost"))
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
        None => true,
    }
}

fn is_self_proxy_target(target_base: &str, listen_port: u16, control_port: u16) -> bool {
    loopback_port_of(target_base)
        .is_some_and(|port| port > 0 && (port == listen_port || port == control_port))
}

async fn proxy_http_request(
    client: &reqwest::Client,
    target_base: &str,
    req: Request,
    backend_cookie_prefix: Option<&str>,
    listen_port: u16,
    control_port: u16,
    mut cancel_rx: Option<watch::Receiver<bool>>,
) -> Response {
    if req.headers().contains_key(BRIDGE_HOP_HEADER) {
        return json_error(StatusCode::LOOP_DETECTED, "Self-proxy loop detected");
    }
    if is_self_proxy_target(target_base, listen_port, control_port) {
        return json_error(
            StatusCode::LOOP_DETECTED,
            "Target backend port matches local bridge listener",
        );
    }

    let is_backend = backend_cookie_prefix.is_some();
    let backend_base_path = if is_backend {
        extract_backend_base_path(target_base)
    } else {
        String::new()
    };
    let target_origin = if is_backend {
        backend_origin_string(target_base)
    } else {
        None
    };

    let (parts, body) = req.into_parts();
    let target_url = match build_http_target_url(target_base, &parts.uri, is_backend) {
        Ok(url) => url,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };

    let reqwest_method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return json_error(StatusCode::METHOD_NOT_ALLOWED, "Unsupported HTTP method"),
    };

    let is_get_or_head = matches!(parts.method, Method::GET | Method::HEAD);
    let mut outgoing = client.request(reqwest_method, &target_url);
    let req_conn_tokens = extract_connection_tokens(&parts.headers);

    let mut combined_cookies: Vec<String> = Vec::new();
    for (name, value) in &parts.headers {
        let lower_name = name.as_str().to_ascii_lowercase();
        if is_hop_by_hop_header(name)
            || req_conn_tokens.contains(&lower_name)
            || lower_name == DESKTOP_TOKEN_HEADER
        {
            continue;
        }
        if is_get_or_head && name == header::CONTENT_LENGTH {
            continue;
        }
        if name == header::COOKIE {
            if let Ok(raw) = value.to_str() {
                let filtered = match backend_cookie_prefix {
                    Some(prefix) => filter_request_cookies_for_backend(raw, prefix),
                    None => strip_desktop_namespaced_cookies(raw),
                };
                if let Some(kept) = filtered {
                    combined_cookies.push(kept);
                }
            }
            continue;
        }
        if is_backend && (name == header::ORIGIN || name == header::REFERER) {
            let replacement = if name == header::REFERER {
                Some(target_base.trim_end_matches('/'))
            } else {
                target_origin.as_deref()
            };
            if let (Ok(raw), Some(base_replacement)) = (value.to_str(), replacement) {
                if let Some(rewritten) =
                    rewrite_loopback_origin_header(raw, listen_port, base_replacement)
                {
                    outgoing = outgoing.header(name.as_str(), rewritten);
                    continue;
                }
            }
        }
        outgoing = outgoing.header(name.as_str(), value.as_bytes());
    }
    if !combined_cookies.is_empty() {
        outgoing = outgoing.header(header::COOKIE.as_str(), combined_cookies.join("; "));
    }
    outgoing = outgoing.header(BRIDGE_HOP_HEADER, "1");

    if !is_get_or_head {
        let hint = body.size_hint();
        if body.is_end_stream() || hint.exact() == Some(0) {
            // Leave body unset so bodyless DELETE/OPTIONS do not emit Transfer-Encoding: chunked.
        } else if hint.exact().is_some_and(|n| n <= SMALL_PROXY_BODY_LIMIT) {
            match axum::body::to_bytes(body, SMALL_PROXY_BODY_LIMIT as usize).await {
                Ok(bytes) if !bytes.is_empty() => {
                    outgoing = outgoing.body(bytes);
                }
                Ok(_) => {}
                Err(_) => {
                    return json_error(StatusCode::BAD_REQUEST, "Failed reading request body");
                }
            }
        } else {
            let stream = body.into_data_stream();
            outgoing = outgoing.body(reqwest::Body::wrap_stream(stream));
        }
    }

    let upstream_res = if let Some(ref mut rx) = cancel_rx {
        if *rx.borrow() {
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "Bridge listener closed");
        }
        tokio::select! {
            res = outgoing.send() => res,
            _ = rx.wait_for(|v| *v) => {
                return json_error(StatusCode::SERVICE_UNAVAILABLE, "Bridge listener closed");
            }
        }
    } else {
        outgoing.send().await
    };

    let upstream_resp = match upstream_res {
        Ok(resp) => resp,
        Err(err) => {
            let label = if is_backend {
                "PocketRisu backend"
            } else {
                "Vite dev server"
            };
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": format!("{label} unreachable at {target_base}: {err}"),
                    "code": if is_backend { "DESKTOP_BACKEND_UNREACHABLE" } else { "DESKTOP_DEV_SERVER_UNREACHABLE" },
                    "backendUrl": target_base,
                })),
            )
                .into_response();
        }
    };

    let status =
        StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    let resp_conn_tokens = extract_connection_tokens(upstream_resp.headers());

    if let Some(headers_mut) = builder.headers_mut() {
        for (name, value) in upstream_resp.headers() {
            let lower_name = name.as_str().to_ascii_lowercase();
            if is_hop_by_hop_header(name)
                || resp_conn_tokens.contains(&lower_name)
                || (is_backend && lower_name == "clear-site-data")
            {
                continue;
            }
            if name == header::SET_COOKIE {
                if let Some(prefix) = backend_cookie_prefix {
                    if let Ok(raw_cookie) = value.to_str() {
                        if let Some(rewritten) =
                            rewrite_set_cookie_for_backend(raw_cookie, prefix, &backend_base_path)
                        {
                            if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                                headers_mut.append(header::SET_COOKIE, hv);
                            }
                        }
                    }
                    continue;
                }
            }
            if status.is_redirection() && name == header::LOCATION && is_backend {
                if let Ok(raw_loc) = value.to_str() {
                    // WHATWG URL parsing strips ASCII tab/newline before it
                    // resolves, so `/\t/127.0.0.1:<port>` becomes a
                    // protocol-relative URL in the WebView. Never forward a
                    // Location carrying control bytes.
                    if raw_loc.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        continue;
                    }
                    if let Some(rewritten) =
                        rewrite_backend_redirect_location(raw_loc, target_base, &backend_base_path)
                    {
                        if let Ok(hv) = HeaderValue::from_str(&rewritten) {
                            headers_mut.append(header::LOCATION, hv);
                            continue;
                        }
                    }
                    let trimmed_loc = raw_loc.trim_start();
                    if trimmed_loc.starts_with("//")
                        || trimmed_loc.starts_with("/\\")
                        || trimmed_loc.starts_with("\\/")
                        || trimmed_loc.starts_with("\\\\")
                    {
                        let safe_loc = collapse_leading_slashes(trimmed_loc);
                        if let Ok(hv) = HeaderValue::from_str(&safe_loc) {
                            headers_mut.append(header::LOCATION, hv);
                        }
                        continue;
                    }
                    if let Ok(parsed_loc) = Url::parse(trimmed_loc) {
                        if is_disallowed_external_redirect(&parsed_loc) {
                            continue;
                        }
                    } else if !is_same_origin_relative_redirect(trimmed_loc, listen_port) {
                        // A relative reference that a WHATWG parser would
                        // resolve off this bridge origin is never forwarded.
                        continue;
                    }
                } else {
                    continue;
                }
            }
            headers_mut.append(name.clone(), value.clone());
        }
    }

    let response_body = if let Some(rx) = cancel_rx {
        let stream = upstream_resp.bytes_stream();
        // On listener teardown end the body with an error rather than a clean
        // EOF: a clean end writes the terminating chunk, and the client would
        // take a truncated SSE stream or export for a complete one.
        Body::from_stream(futures_util::stream::unfold(
            (stream, rx, false),
            |(mut stream, mut rx, ended)| async move {
                if ended {
                    return None;
                }
                let aborted = || {
                    Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "Bridge listener closed"))
                };
                if *rx.borrow() {
                    return Some((aborted(), (stream, rx, true)));
                }
                let next_item = tokio::select! {
                    item = stream.next() => Some(item),
                    _ = rx.wait_for(|v| *v) => None,
                };
                match next_item {
                    Some(Some(res)) => Some((res.map_err(std::io::Error::other), (stream, rx, false))),
                    Some(None) => None,
                    None => Some((aborted(), (stream, rx, true))),
                }
            },
        ))
    } else {
        Body::from_stream(upstream_resp.bytes_stream())
    };
    builder
        .body(response_body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_frontend(state: &ListenerState, req: Request, inject_globals: bool) -> Response {
    let backend_insecure = if inject_globals {
        let (target_base, _) = state.resolve_target();
        is_remote_insecure_http(&target_base)
    } else {
        false
    };

    match &state.core.asset_source {
        AssetSource::ViteDevProxy { dev_url } => {
            if inject_globals {
                return serve_vite_injected_html(
                    &state.core.proxy_client,
                    dev_url,
                    req,
                    backend_insecure,
                )
                .await;
            }
            proxy_http_request(
                &state.core.proxy_client,
                dev_url,
                req,
                None,
                state.listen_port,
                state.core.control_port,
                Some(state.cancel_rx.clone()),
            )
            .await
        }
        #[cfg(feature = "desktop-shell")]
        AssetSource::TauriBundled(app_handle) => {
            if !matches!(*req.method(), Method::GET | Method::HEAD) {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            let Some(asset_path) = normalize_asset_path(req.uri().path()) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let if_none_match = req
                .headers()
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if !inject_globals {
                if let (Some(hdr), Ok(cache)) =
                    (if_none_match.as_deref(), state.core.static_etag_cache.read())
                {
                    if let Some(cached_etag) = cache.get(&asset_path) {
                        if if_none_match_matches(hdr, cached_etag) {
                            let cache_control = if asset_path.starts_with("assets/") {
                                "public, max-age=31536000, immutable"
                            } else {
                                "no-cache"
                            };
                            return Response::builder()
                                .status(StatusCode::NOT_MODIFIED)
                                .header(header::CACHE_CONTROL, cache_control)
                                .header(header::ETAG, cached_etag.as_str())
                                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                                .body(Body::empty())
                                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                        }
                    }
                }
            }
            let Some(asset) = app_handle.asset_resolver().get(asset_path.clone()) else {
                return StatusCode::NOT_FOUND.into_response();
            };

            build_static_asset_response(
                asset.bytes,
                &asset.mime_type,
                &asset_path,
                inject_globals,
                backend_insecure,
                *req.method() == Method::HEAD,
                if_none_match.as_deref(),
                Some(&state.core.static_etag_cache),
            )
        }
        AssetSource::Directory(root_dir) => {
            if !matches!(*req.method(), Method::GET | Method::HEAD) {
                return StatusCode::METHOD_NOT_ALLOWED.into_response();
            }
            let Some(asset_path) = normalize_asset_path(req.uri().path()) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let is_head = *req.method() == Method::HEAD;
            let if_none_match = req
                .headers()
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let root = root_dir.clone();
            let rel = asset_path.clone();
            let read_res = tokio::task::spawn_blocking(move || {
                let file_path = resolve_safe_file(&root, &rel)?;
                let bytes = std::fs::read(&file_path).ok()?;
                let mime = mime_guess::from_path(&file_path)
                    .first_or_octet_stream()
                    .essence_str()
                    .to_string();
                Some((bytes, mime))
            })
            .await
            .ok()
            .flatten();
            let Some((bytes, mime)) = read_res else {
                return StatusCode::NOT_FOUND.into_response();
            };

            build_static_asset_response(
                bytes,
                &mime,
                &asset_path,
                inject_globals,
                backend_insecure,
                is_head,
                if_none_match.as_deref(),
                None,
            )
        }
    }
}

async fn serve_vite_injected_html(
    client: &reqwest::Client,
    dev_url: &str,
    req: Request,
    backend_insecure: bool,
) -> Response {
    let target_url = match build_http_target_url(dev_url, req.uri(), false) {
        Ok(u) => u,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err),
    };
    let is_head = *req.method() == Method::HEAD;

    let resp = match client.get(&target_url).send().await {
        Ok(r) => r,
        Err(err) => {
            let escaped_dev_url = crate::setup_page::escape_html(dev_url);
            let escaped_err = crate::setup_page::escape_html(&err.to_string());
            let html = format!(
                "<!DOCTYPE html><html><body style=\"font-family:sans-serif;background:#111318;color:#eef1f7;padding:32px;\">\
                 <h2>Vite dev server unavailable</h2>\
                 <p>Could not reach Vite dev server at <code>{escaped_dev_url}</code> ({escaped_err}).</p>\
                 <p>Start desktop development with <code>pnpm run tauri:dev</code> or build a packaged binary with <code>pnpm run tauri:build</code>.</p>\
                 </body></html>"
            );
            let mut res = (StatusCode::BAD_GATEWAY, Html(html)).into_response();
            res.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return res;
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let body_text = match resp.text().await {
        Ok(text) => text,
        Err(err) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("Failed to read Vite HTML response: {err}"),
            );
        }
    };

    let injected = inject_desktop_globals(&body_text, backend_insecure);
    let bytes = injected.into_bytes();

    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "same-origin")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::CONTENT_SECURITY_POLICY, APP_DOCUMENT_BASELINE_CSP)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(if is_head {
            Body::empty()
        } else {
            Body::from(bytes)
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn percent_decode_utf8(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[idx + 1] as char).to_digit(16)?;
            let lo = (bytes[idx + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn normalize_asset_path(raw_path: &str) -> Option<String> {
    let decoded = percent_decode_utf8(raw_path)?;
    if decoded.contains('\0') || decoded.contains('\\') {
        return None;
    }
    let trimmed = decoded.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some("index.html".to_string());
    }
    // Canonicalize `.` and empty segments so `/./index.html` is the same
    // document as `/index.html` (it must get the desktop globals and
    // no-store headers too); `..` is never allowed.
    let mut segments: Vec<&str> = Vec::new();
    for segment in trimmed.split('/') {
        match segment {
            ".." => return None,
            "" | "." => {}
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Some("index.html".to_string());
    }
    let joined = segments.join("/");
    if joined.eq_ignore_ascii_case("index.html") {
        return Some("index.html".to_string());
    }
    Some(joined)
}

fn resolve_safe_file(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut joined = root.to_path_buf();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(part) => joined.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    let canon_root = std::fs::canonicalize(root).ok()?;
    let canon_joined = std::fs::canonicalize(&joined).ok()?;
    if canon_joined.starts_with(&canon_root) && canon_joined.is_file() {
        Some(canon_joined)
    } else {
        None
    }
}

fn compute_static_asset_etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("\"{:x}-{hash:016x}\"", bytes.len())
}

fn normalize_etag(tag: &str) -> &str {
    let trimmed = tag.trim();
    trimmed.strip_prefix("W/").unwrap_or(trimmed).trim()
}

fn if_none_match_matches(header_val: &str, etag: &str) -> bool {
    let target = normalize_etag(etag);
    header_val.split(',').any(|candidate| {
        let c = candidate.trim();
        c == "*" || normalize_etag(c) == target
    })
}

#[allow(clippy::too_many_arguments)]
fn build_static_asset_response(
    bytes: Vec<u8>,
    mime: &str,
    asset_path: &str,
    inject_globals: bool,
    backend_insecure: bool,
    is_head: bool,
    if_none_match: Option<&str>,
    etag_cache: Option<&StdRwLock<HashMap<String, String>>>,
) -> Response {
    let (final_bytes, content_type, cache_control) = if inject_globals {
        let html = String::from_utf8_lossy(&bytes);
        let injected = inject_desktop_globals(&html, backend_insecure).into_bytes();
        (injected, "text/html; charset=utf-8", "no-store")
    } else if asset_path.starts_with("assets/") {
        (bytes, mime, "public, max-age=31536000, immutable")
    } else {
        (bytes, mime, "no-cache")
    };

    if inject_globals {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::REFERRER_POLICY, "same-origin")
            .header(header::X_FRAME_OPTIONS, "DENY")
            .header(header::CONTENT_SECURITY_POLICY, APP_DOCUMENT_BASELINE_CSP)
            .header(header::CONTENT_LENGTH, final_bytes.len())
            .body(if is_head {
                Body::empty()
            } else {
                Body::from(final_bytes)
            })
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let etag = compute_static_asset_etag(&final_bytes);
    if let Some(cache) = etag_cache {
        if let Ok(mut guard) = cache.write() {
            guard.insert(asset_path.to_string(), etag.clone());
        }
    }
    if if_none_match.is_some_and(|hdr| if_none_match_matches(hdr, &etag)) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::ETAG, etag)
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ETAG, etag)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_LENGTH, final_bytes.len())
        .body(if is_head {
            Body::empty()
        } else {
            Body::from(final_bytes)
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::backend_cookie_prefix;

    #[test]
    fn relative_redirect_resolution_and_loopback_ports() {
        assert!(is_same_origin_relative_redirect("/api/x?y=1", 23000));
        assert!(is_same_origin_relative_redirect("next", 23000));
        // Tab/newline would be stripped by the WebView's WHATWG parser.
        assert!(!is_same_origin_relative_redirect("/\t/127.0.0.1:9/x", 23000));
        assert_eq!(loopback_port_of("http://127.0.0.1:23707"), Some(23707));
        assert_eq!(loopback_port_of("http://localhost:6001/sub"), Some(6001));
        assert_eq!(loopback_port_of("http://[::1]:7000"), Some(7000));
        assert_eq!(loopback_port_of("https://example.com:6001"), None);
    }

    #[test]
    fn asset_paths_canonicalize_dot_segments() {
        assert_eq!(normalize_asset_path("/./index.html").as_deref(), Some("index.html"));
        assert_eq!(normalize_asset_path("/INDEX.HTML").as_deref(), Some("index.html"));
        assert_eq!(normalize_asset_path("//a/./b").as_deref(), Some("a/b"));
        assert_eq!(normalize_asset_path("/./").as_deref(), Some("index.html"));
        assert!(normalize_asset_path("/a/../b").is_none());
    }

    #[test]
    fn detects_self_proxy_loopback_targets() {
        assert!(is_self_proxy_target("http://127.0.0.1:18001", 18001, 49000));
        assert!(is_self_proxy_target("http://localhost:49000/sub", 18001, 49000));
        assert!(is_self_proxy_target("http://[::1]:18001", 18001, 49000));
        assert!(is_self_proxy_target("http://127.0.0.2:80", 80, 49000));
        assert!(is_self_proxy_target("http://localhost", 80, 49000));
        assert!(!is_self_proxy_target("http://127.0.0.1:6001", 18001, 49000));
        assert!(!is_self_proxy_target("https://example.com:18001", 18001, 49000));
    }

    #[test]
    fn control_reserved_ports_exclude_active_and_saved_loopback_backends() {
        let mut backend_ports = std::collections::BTreeMap::new();
        backend_ports.insert("http://localhost:41002".to_string(), 19002);
        let resolved = ResolvedBackendConfig {
            backend_url: "http://127.0.0.1:41001".to_string(),
            source: ConfigSource::Env,
            env_override: Some("http://127.0.0.1:41001".to_string()),
            env_override_error: None,
            saved_url: Some("http://[::1]:41003".to_string()),
            backend_ports,
        };
        let reserved = collect_control_reserved_ports(&resolved);
        assert!(reserved.contains(&41001));
        assert!(reserved.contains(&41002));
        assert!(reserved.contains(&41003));
        assert!(reserved.contains(&19002));
        assert!(reserved.contains(&deterministic_port_for_backend("http://127.0.0.1:41001")));
    }

    #[tokio::test]
    async fn proxy_http_request_rejects_self_listen_port_and_hop_header_with_508() {
        let client = configure_client_tls(reqwest::Client::builder(), None)
            .unwrap()
            .build()
            .unwrap();
        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/test_auth")
            .body(Body::empty())
            .unwrap();
        let resp = proxy_http_request(
            &client,
            "http://127.0.0.1:18001",
            req,
            Some("__pr_test_"),
            18001,
            49000,
            None,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::LOOP_DETECTED);

        let hop_req = Request::builder()
            .method(Method::GET)
            .uri("/api/test_auth")
            .header(BRIDGE_HOP_HEADER, "1")
            .body(Body::empty())
            .unwrap();
        let hop_resp = proxy_http_request(
            &client,
            "http://127.0.0.1:6001",
            hop_req,
            Some("__pr_test_"),
            18001,
            49000,
            None,
        )
        .await;
        assert_eq!(hop_resp.status(), StatusCode::LOOP_DETECTED);
    }

    #[tokio::test]
    async fn loopback_backend_own_port_is_never_bound_as_bridge_origin() {
        let dir = tempfile::tempdir().unwrap();
        let backend = "http://127.0.0.1:23707";
        let listener = bind_stable_loopback_port(dir.path(), backend, None, 0).await.unwrap();
        assert_ne!(listener.local_addr().unwrap().port(), 23707);
    }

    #[tokio::test]
    async fn legacy_fixed_port_is_not_reused_for_new_backend_origin() {
        let dir = tempfile::tempdir().unwrap();
        let fixed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let fixed_port = fixed.local_addr().unwrap().port();
        drop(fixed);
        let first =
            bind_stable_loopback_port(dir.path(), "http://127.0.0.1:6001", Some(fixed_port), 0)
                .await
                .unwrap();
        let first_port = first.local_addr().unwrap().port();
        assert_ne!(first_port, fixed_port);
        persist_backend_port(dir.path(), "http://127.0.0.1:6001", first_port).unwrap();
        drop(first);
        let second =
            bind_stable_loopback_port(dir.path(), "http://127.0.0.1:6002", Some(fixed_port), 0)
                .await
                .unwrap();
        assert_ne!(second.local_addr().unwrap().port(), first_port);
        assert_ne!(second.local_addr().unwrap().port(), fixed_port);
        let restored =
            bind_stable_loopback_port(dir.path(), "http://127.0.0.1:6001", Some(fixed_port), 0)
                .await
                .unwrap();
        assert_eq!(restored.local_addr().unwrap().port(), first_port);
    }

    #[test]
    fn backend_path_matching_is_segment_aware() {
        assert!(is_backend_path("/api/test_auth"));
        assert!(is_backend_path("/api"));
        assert!(is_backend_path("/proxy"));
        assert!(is_backend_path("/proxy2"));
        assert!(is_backend_path("/hub-proxy/character"));
        assert!(is_backend_path("/proxy-stream-jobs/123/ws"));

        assert!(!is_backend_path("/"));
        assert!(!is_backend_path("/assets/index.js"));
        assert!(!is_backend_path("/api-docs.html"));
        assert!(!is_backend_path("/proxy-icon.png"));
        assert!(!is_backend_path("/__desktop/setup"));
    }

    #[test]
    fn injects_globals_inside_head() {
        let input =
            "<!DOCTYPE html><html><head><meta charset=\"UTF-8\"></head><body></body></html>";
        let out = inject_client_globals(input, false, false);
        assert!(out.starts_with("<!DOCTYPE html><html><head><script>globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true; globalThis.__POCKETRISU_DESKTOP_BACKEND_INSECURE__ = false;</script><meta"));
        let insecure_out = inject_client_globals(input, true, false);
        assert!(insecure_out.contains("globalThis.__POCKETRISU_DESKTOP_BACKEND_INSECURE__ = true;"));
        let android_out = inject_client_globals(input, false, true);
        assert!(android_out.contains("globalThis.__POCKETRISU_ANDROID__ = true;"));
    }

    #[test]
    fn formats_rfc5987_content_disposition() {
        assert_eq!(
            format_content_disposition_attachment("backup.bin"),
            "attachment; filename=\"backup.bin\"; filename*=UTF-8''backup.bin"
        );
        assert_eq!(
            format_content_disposition_attachment("캐릭터.charx"),
            "attachment; filename=\"___.charx\"; filename*=UTF-8''%EC%BA%90%EB%A6%AD%ED%84%B0.charx"
        );
    }

    #[test]
    fn detects_remote_insecure_http_backends() {
        assert!(!is_remote_insecure_http("http://127.0.0.1:6001"));
        assert!(!is_remote_insecure_http("http://localhost:6001"));
        assert!(!is_remote_insecure_http("http://[::1]:6001"));
        assert!(!is_remote_insecure_http("https://risu.example.com"));
        assert!(is_remote_insecure_http("http://192.168.1.25:6001"));
        assert!(is_remote_insecure_http("http://risu.tailnet.ts.net:6001"));
    }

    #[test]
    fn normalizes_percent_decoded_asset_paths_and_rejects_traversal() {
        assert_eq!(normalize_asset_path("/").as_deref(), Some("index.html"));
        assert_eq!(
            normalize_asset_path("/assets/my%20file.js").as_deref(),
            Some("assets/my file.js")
        );
        assert!(normalize_asset_path("/assets/%2e%2e/secret").is_none());
        assert!(normalize_asset_path("/assets/bad%00name.js").is_none());
        assert!(normalize_asset_path("/assets/bad%5cname.js").is_none());
        assert!(normalize_asset_path("/assets/%ZZbad.js").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_safe_file_rejects_symlink_escaping_asset_root() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, b"top-secret").unwrap();
        let ok_file = root.path().join("index.html");
        std::fs::write(&ok_file, b"<html>ok</html>").unwrap();

        let escape_link = root.path().join("leak.txt");
        symlink(&secret, &escape_link).unwrap();

        assert!(resolve_safe_file(root.path(), "index.html").is_some());
        assert!(resolve_safe_file(root.path(), "leak.txt").is_none());
    }

    #[test]
    fn strips_desktop_namespaced_cookies_for_non_backend_targets() {
        let prefix = backend_cookie_prefix("http://127.0.0.1:6001");
        let raw = format!("__theme=dark; {prefix}risu-session=secret; other=1");
        assert_eq!(
            strip_desktop_namespaced_cookies(&raw).as_deref(),
            Some("__theme=dark; other=1")
        );
        let only_desktop = format!("{prefix}risu-session=secret");
        assert_eq!(strip_desktop_namespaced_cookies(&only_desktop), None);
    }

    #[test]
    fn namespaces_and_filters_cookies_per_backend() {
        let prefix_a = backend_cookie_prefix("http://127.0.0.1:6001");
        let prefix_b = backend_cookie_prefix("http://127.0.0.1:6002");

        let raw = "risu-session=abc123; HttpOnly; SameSite=Strict; Secure; Domain=risu.example.com; Max-Age=604800; Path=/";
        let rewritten_a = rewrite_set_cookie_for_backend(raw, &prefix_a, "").unwrap();
        assert_eq!(
            rewritten_a,
            format!(
                "{prefix_a}risu-session=abc123; HttpOnly; SameSite=Strict; Max-Age=604800; Path=/"
            )
        );

        let subpath_raw =
            "risu-session=sub; HttpOnly; SameSite=None; Secure; Domain=risu.example.com; Path=/risu";
        assert_eq!(
            rewrite_set_cookie_for_backend(subpath_raw, &prefix_a, "/risu").as_deref(),
            Some(format!("{prefix_a}risu-session=sub; HttpOnly; SameSite=Lax; Path=/").as_str())
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("sid=1; Path=/risu/api", &prefix_a, "/risu").as_deref(),
            Some(format!("{prefix_a}sid=1; Path=/api").as_str())
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("sid=1; Path=/risu//api", &prefix_a, "/risu").as_deref(),
            Some(format!("{prefix_a}sid=1; Path=/api").as_str())
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("malformed-no-equals", &prefix_a, ""),
            None
        );
        assert_eq!(
            rewrite_set_cookie_for_backend("=empty-name; Path=/", &prefix_a, ""),
            None
        );

        let mixed_cookie_header = format!(
            "unprefixed=leak; {prefix_a}risu-session=tokenA; {prefix_b}risu-session=tokenB"
        );
        assert_eq!(
            filter_request_cookies_for_backend(&mixed_cookie_header, &prefix_a).as_deref(),
            Some("risu-session=tokenA")
        );
        assert_eq!(
            filter_request_cookies_for_backend(&mixed_cookie_header, &prefix_b).as_deref(),
            Some("risu-session=tokenB")
        );

        let only_a_cookie = format!("{prefix_a}risu-session=tokenA");
        assert_eq!(
            filter_request_cookies_for_backend(&only_a_cookie, &prefix_b),
            None
        );
    }

    #[test]
    fn rewrites_loopback_origin_and_subpath_referer() {
        let target_base = "https://risu.example.com/risu";
        let target_origin = backend_origin_string(target_base).unwrap();
        assert_eq!(target_origin, "https://risu.example.com");

        assert_eq!(
            rewrite_loopback_origin_header("http://127.0.0.1:31001", 31001, &target_origin)
                .as_deref(),
            Some("https://risu.example.com")
        );
        assert_eq!(
            rewrite_loopback_origin_header(
                "http://127.0.0.1:31001/chat?id=1",
                31001,
                target_base.trim_end_matches('/'),
            )
            .as_deref(),
            Some("https://risu.example.com/risu/chat?id=1")
        );
    }

    #[test]
    fn enforces_strict_loopback_host_header_and_rewrites_backend_redirects() {
        let mut missing_host = HeaderMap::new();
        assert!(!is_loopback_host(&missing_host, 31001));

        missing_host.insert(header::HOST, HeaderValue::from_static("127.0.0.1"));
        assert!(!is_loopback_host(&missing_host, 31001));
        assert!(is_loopback_host(&missing_host, 80));

        let mut wrong_port = HeaderMap::new();
        wrong_port.insert(header::HOST, HeaderValue::from_static("127.0.0.1:31002"));
        assert!(!is_loopback_host(&wrong_port, 31001));

        let mut valid_host = HeaderMap::new();
        valid_host.insert(header::HOST, HeaderValue::from_static("localhost:31001"));
        assert!(is_loopback_host(&valid_host, 31001));

        assert_eq!(
            rewrite_backend_redirect_location(
                "https://risu.example.com/subpath/api/done?ok=1",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/api/done?ok=1")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "/subpath/login",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/login")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "https://evil.example/login",
                "https://risu.example.com/subpath",
                "/subpath",
            ),
            None
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "https://risu.example.com//evil.example/phish",
                "https://risu.example.com",
                "",
            )
            .as_deref(),
            Some("/evil.example/phish")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "/subpath///evil.example/phish",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/evil.example/phish")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "HTTPS://RISU.EXAMPLE.COM:443/subpath/api/done?ok=1",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/api/done?ok=1")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "https://risu.example.com/subpath/\\evil.example",
                "https://risu.example.com/subpath",
                "/subpath",
            )
            .as_deref(),
            Some("/evil.example")
        );
        assert_eq!(
            rewrite_backend_redirect_location(
                "javascript:alert(1)",
                "https://risu.example.com/subpath",
                "/subpath",
            ),
            None
        );
    }

    #[test]
    fn strips_partitioned_attribute_from_rewritten_loopback_cookies() {
        let prefix = backend_cookie_prefix("https://risu.example.com");
        assert_eq!(
            rewrite_set_cookie_for_backend(
                "sid=abc; Secure; HttpOnly; Partitioned; SameSite=None; Path=/",
                &prefix,
                "",
            )
            .as_deref(),
            Some(format!("{prefix}sid=abc; HttpOnly; SameSite=Lax; Path=/").as_str())
        );
    }
    #[test]
    fn rejects_subpath_escape_in_http_and_ws_target_urls() {
        let base = "https://risu.example.com/risu";
        let nested_base = "https://risu.example.com/a/b";

        // Normal paths and dot segments staying inside the configured subpath remain allowed.
        assert_eq!(
            build_http_target_url(base, &"/api/test_auth".parse::<Uri>().unwrap(), true).unwrap(),
            "https://risu.example.com/risu/api/test_auth"
        );
        assert_eq!(
            build_http_target_url(
                base,
                &"/api/v1/../v2?next=../../other".parse::<Uri>().unwrap(),
                true
            )
            .unwrap(),
            "https://risu.example.com/risu/api/v2?next=../../other"
        );
        assert_eq!(
            build_ws_target_url(base, "/proxy-stream-jobs/job-1/ws?risu-auth=tok", true).unwrap(),
            "wss://risu.example.com/risu/proxy-stream-jobs/job-1/ws?risu-auth=tok"
        );
        assert!(build_http_target_url(
            "https://risu.example.com",
            &"/api/../healthz".parse::<Uri>().unwrap(),
            true
        )
        .is_err());
        assert!(build_http_target_url(
            "https://risu.example.com",
            &"/api/%2e%2e%2fhealthz".parse::<Uri>().unwrap(),
            true
        )
        .is_err());
        assert!(build_http_target_url(
            "https://risu.example.com",
            &"/api/%2e%2e/healthz".parse::<Uri>().unwrap(),
            true
        )
        .is_err());

        for disallowed in [
            "http://0.0.0.0/secret",
            "http://[::]/secret",
            "http://[::ffff:127.0.0.1]/secret",
            "http://[::ffff:0.0.0.0]/secret",
            "http://LOCALHOST./secret",
            "http://sub.localhost/secret",
        ] {
            let parsed = Url::parse(disallowed).unwrap();
            assert!(is_disallowed_external_redirect(&parsed), "must block {disallowed}");
        }

        // Same-host dot-segment escapes (raw, encoded, slash-encoded, backslash, prefix-sibling) are rejected.
        for bad_http in [
            "/..",
            "/../admin",
            "/api/../../admin",
            "/api/../../risu-admin/secret",
            "/api/../../risu/api/test",
            "/api/%2e%2e/%2e%2e/admin",
            "/api/%2e%2e%2f%2e%2e/admin",
            "/api/..%5c..%5cadmin",
        ] {
            let uri: Uri = bad_http.parse().unwrap();
            assert!(
                build_http_target_url(base, &uri, true).is_err(),
                "expected HTTP subpath escape to be rejected: {bad_http}"
            );
            assert!(
                build_http_target_url(nested_base, &uri, true).is_err(),
                "expected nested HTTP subpath escape to be rejected: {bad_http}"
            );
        }

        for bad_ws in [
            "/..",
            "/proxy-stream-jobs/../../other/ws",
            "/proxy-stream-jobs/../../risu-other/ws",
            "/proxy-stream-jobs/%2e%2e/%2e%2e/other/ws",
            "/proxy-stream-jobs/..%2f..%2fother/ws",
            "/proxy-stream-jobs/..\\..\\other/ws",
            "@evil.example/ws",
        ] {
            assert!(
                build_ws_target_url(base, bad_ws, true).is_err(),
                "expected WS subpath escape to be rejected: {bad_ws}"
            );
        }
    }

    #[test]
    fn external_redirect_guard_blocks_loopback_unspecified_and_mapped_aliases() {
        for disallowed in [
            "http://127.0.0.1:18000/setup",
            "http://[::1]:18000/setup",
            "http://0.0.0.0:18000/setup",
            "http://[::]:18000/setup",
            "http://[::ffff:127.0.0.1]:18000/setup",
            "http://[::ffff:0.0.0.0]:18000/setup",
            "http://localhost:18000/setup",
            "http://localhost.:18000/setup",
            "http://sub.localhost:18000/setup",
            "javascript:alert(1)",
            "file:///etc/passwd",
        ] {
            let parsed = Url::parse(disallowed).unwrap();
            assert!(
                is_disallowed_external_redirect(&parsed),
                "expected disallowed external redirect: {disallowed}"
            );
        }
        let allowed = Url::parse("https://example.com/callback").unwrap();
        assert!(!is_disallowed_external_redirect(&allowed));
    }

    #[tokio::test]
    async fn sweep_staged_downloads_keeps_active_files_and_removes_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let staged_dir = dir.path().join(".staged-downloads");
        std::fs::create_dir_all(&staged_dir).unwrap();
        let active_path = staged_dir.join("activefile");
        let orphan_path = staged_dir.join("orphanfile");
        std::fs::write(&active_path, b"keep-me").unwrap();
        std::fs::write(&orphan_path, b"drop-me").unwrap();

        let core = Arc::new(SharedBridgeCore {
            fixed_port: None,
            config_dir: dir.path().to_path_buf(),
            staged_dir: staged_dir.clone(),
            env_backend_url: None,
            env_override_error: None,
            control_origin: "http://127.0.0.1:0".to_string(),
            control_port: 0,
            desktop_token: "tok".to_string(),
            cookie_salt: "0".repeat(64),
            proxy_client: configure_client_tls(reqwest::Client::builder(), None)
                .unwrap()
                .build()
                .unwrap(),
            probe_client: configure_client_tls(reqwest::Client::builder(), None)
                .unwrap()
                .build()
                .unwrap(),
            ws_connector: None,
            asset_source: AssetSource::Directory(dir.path().to_path_buf()),
            app_version: "1.19.0".to_string(),
            active: StdRwLock::new(ActiveSelection {
                backend_url: "http://127.0.0.1:0".to_string(),
                source: ConfigSource::Saved,
                origin: "http://127.0.0.1:0".to_string(),
                port: 0,
            }),
            addr_file: None,
            shutdown_senders: StdMutex::new(HashMap::new()),
            listener_cancels: StdMutex::new(HashMap::new()),
            listeners: TokioMutex::new(HashMap::new()),
            staged_downloads: StdMutex::new(StagedDownloadStore::default()),
            static_etag_cache: StdRwLock::new(HashMap::new()),
        });
        {
            let guard = StagedPathGuard::acquire(&core, active_path.clone());
            sweep_staged_downloads(&core).await;
            assert!(active_path.exists(), "active path must remain untouched during sweep");
            assert!(!orphan_path.exists(), "untracked orphan must be removed by sweep");
            drop(guard);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!active_path.exists(), "releasing active guard without entry removes deferred file");
    }
}
