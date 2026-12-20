//! PocketRisu server entry: binds loopback (or HOST/PORT), serves the static
//! dist and the /api routes, shuts down gracefully.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = match pocketrisu_server::routes::Config::parse_args(args.iter()) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return,
        Err(msg) => {
            eprintln!("{msg}");
            usage();
            std::process::exit(2);
        }
    };
    pocketrisu_server::state::ensure_rustls_crypto_provider();
    if let Some(dist) = &config.dist {
        if let Err(err) = validate_dist_dir(dist) {
            eprintln!("invalid --dist directory: {err}");
            std::process::exit(2);
        }
    }
    let _ = std::fs::create_dir_all(&config.save);
    if std::env::var_os("SQLITE_TMPDIR").is_none_or(|v| v.is_empty()) {
        let abs_save = std::fs::canonicalize(&config.save).unwrap_or_else(|_| {
            std::env::current_dir()
                .map(|cwd| cwd.join(&config.save))
                .unwrap_or_else(|_| config.save.clone())
        });
        std::env::set_var("SQLITE_TMPDIR", &abs_save);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|err| {
            eprintln!("failed to build tokio runtime: {err}");
            std::process::exit(1);
        });
    rt.block_on(async_main(config));
}

async fn async_main(config: pocketrisu_server::routes::Config) {
    let dist_dir = config.dist.clone();
    let addr = config.bind_addr();
    let port = addr.port();
    let save_dir = config.save.clone();
    let host = Some(addr.ip());

    let shared = match pocketrisu_server::db::open_db(&save_dir) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("failed to open database: {err}");
            std::process::exit(1);
        }
    };
    let acceptor = match resolve_tls(&config) {
        Ok(acceptor) => acceptor,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    };
    let state = pocketrisu_server::state::AppState::new(Arc::new(shared), save_dir.clone(), dist_dir.clone());
    // /api/tunnel/start mirrors server.cjs activeHttpsMode: an https listener
    // needs `cloudflared tunnel --no-tls-verify --url https://localhost:<port>`.
    state.is_https.store(acceptor.is_some(), std::sync::atomic::Ordering::Relaxed);
    {
        let state_migrate = state.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let inlay_dir = state_migrate.inlay_dir();
            pocketrisu_server::inlay::migrate_inlays_to_filesystem(&state_migrate.db, &inlay_dir);
        })
        .await;
    }
    let app = pocketrisu_server::routes::build_app(state.clone());

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|err| {
            eprintln!("failed to bind: {err}");
            std::process::exit(1);
        });
    let local_addr = listener.local_addr().ok();
    let bound_port = local_addr.map(|a| a.port()).unwrap_or(port);
    state.port.store(bound_port, std::sync::atomic::Ordering::Relaxed);
    *state.bound_host.lock().unwrap_or_else(|e| e.into_inner()) =
        local_addr.map(|a| a.ip()).or(host);
    let scheme = if acceptor.is_some() { "https" } else { "http" };
    // IPv6 literals must be bracketed to form a valid URL (`http://[::1]:p`).
    let host_str = match host {
        Some(std::net::IpAddr::V6(v6)) => format!("[{v6}]"),
        Some(h) => h.to_string(),
        None => "127.0.0.1".into(),
    };
    let _ = writeln!(std::io::stdout(), "listening on {scheme}://{host_str}:{bound_port}");
    let _ = writeln!(
        std::io::stdout(),
        "PocketRisu server listening on {scheme}://{host_str}:{bound_port} (save dir: {})",
        save_dir.display()
    );

    let _ = tokio::fs::create_dir_all(&save_dir).await;
    sweep_stale_backup_tmp(&state.backups_dir);
    if let Some(configured) = state.backups_dir_config.lock().await.clone() {
        let configured_path = PathBuf::from(configured);
        if configured_path != state.backups_dir {
            sweep_stale_backup_tmp(&configured_path);
        }
    }
    let _ = state.db.kv_del_prefix("__import_stage/");
    let model_gc = tokio::spawn(pocketrisu_server::model_jobs::cleanup_loop(state.clone())).abort_handle();
    let proxy_gc = tokio::spawn(pocketrisu_server::proxy_stream::gc_proxy_stream_jobs(state.clone())).abort_handle();
    let wal_gc = tokio::spawn({
        let state = state.clone();
        async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tick.tick().await;
                let state_ref = state.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = state_ref.db.checkpoint_wal();
                })
                .await;
            }
        }
    })
    .abort_handle();
    let bg_handles = vec![model_gc, proxy_gc, wal_gc];

    let shutdown = async move {
        let sig = wait_for_shutdown_signal().await;
        let _ = writeln!(std::io::stdout(), "Received {sig}, flushing pending data...");
    };

    match acceptor {
        Some(acceptor) => pocketrisu_server::tls::serve_https(listener, acceptor, app, shutdown).await,
        None => pocketrisu_server::tls::serve_http(listener, app, shutdown).await,
    }
    for handle in &bg_handles {
        handle.abort();
    }
    pocketrisu_server::routes::stop_tunnel_pub(&state).await;
    // server.cjs: give an in-flight backup import up to 10s to land before
    // flushing, and never flush over a half-applied import.
    let import_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while (state.import_in_progress.load(std::sync::atomic::Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(std::sync::atomic::Ordering::Acquire))
        && std::time::Instant::now() < import_deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let import_still_running = state.import_in_progress.load(std::sync::atomic::Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(std::sync::atomic::Ordering::Acquire);
    if import_still_running {
        eprintln!("[Shutdown] backup import still running; skipping pending-db flush");
    }
    // Stop running model jobs before truncating their WAL.
    for handle in state.model_jobs.map.lock().unwrap_or_else(|e| e.into_inner()).values() {
        handle.abort.cancel();
    }
    let patch_guard = if import_still_running {
        None
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(10), state.patch_lock.lock()).await.ok()
    };
    let flush = patch_guard.is_some();
    let state_flush = state.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if flush {
            let _ = pocketrisu_server::routes::flush_pending_db_unlocked_pub(&state_flush);
        }
        let _ = state_flush.db.checkpoint_wal();
        let _ = state_flush.log_store.checkpoint_wal();
        let _ = state_flush.request_log_store.checkpoint_wal();
        if let Ok(conn) = state_flush.model_jobs.db.lock() {
            let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |_| Ok(()));
        }
        pocketrisu_server::db::ensure_private_sqlite_files(&state_flush.save_dir.join("model-jobs.db"));
    })
    .await;
    drop(patch_guard);
    state.sessions.persist();
    for (ms, level, message) in state.logs.lines.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        let _ = writeln!(std::io::stdout(), "[{ms} {}] {message}", level);
    }
    let _ = std::io::stdout().flush();
}

fn is_stale_backup_tmp_name(name: &str) -> bool {
    let Some(mid) = name.strip_prefix("risu-backup-").and_then(|s| s.strip_suffix(".bin.tmp")) else {
        return false;
    };
    !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit())
}

fn sweep_stale_backup_tmp(backups_dir: &std::path::Path) {
    const STALE_MS: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    let Ok(entries) = std::fs::read_dir(backups_dir) else { return };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_stale_backup_tmp_name(&name) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= STALE_MS);
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() -> &'static str {
    let ctrl_c = tokio::signal::ctrl_c();
    let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
    tokio::select! {
        _ = ctrl_c => "SIGINT",
        _ = async { match term { Some(mut s) => { s.recv().await; }, None => std::future::pending().await } } => "SIGTERM",
        _ = async { match sighup { Some(mut s) => { s.recv().await; }, None => std::future::pending().await } } => "SIGHUP",
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "SIGINT"
}

/// TLS is enabled when a certificate pair is available: explicit `--tls-cert`/
/// `--tls-key`, otherwise the `server/node/ssl/certificate` pair server.cjs uses.
/// An absent default pair keeps plain HTTP, as in the Node backend.
fn resolve_tls(
    config: &pocketrisu_server::routes::Config,
) -> Result<Option<tokio_rustls::TlsAcceptor>, String> {
    if config.no_tls {
        return Ok(None);
    }
    let paths = match (config.tls_cert.clone(), config.tls_key.clone()) {
        (Some(cert), Some(key)) => Some((cert, key)),
        _ => std::env::current_dir()
            .ok()
            .and_then(|cwd| pocketrisu_server::tls::default_cert_paths(&cwd)),
    };
    let Some((cert, key)) = paths else { return Ok(None) };
    match pocketrisu_server::tls::load_acceptor(&cert, &key) {
        Ok(acceptor) => Ok(Some(acceptor)),
        Err(err) if config.tls_cert.is_some() => Err(format!("TLS setup failed: {err}")),
        // Auto-detected default certificate: warn and stay on HTTP, like server.cjs.
        Err(err) => {
            eprintln!("[Server] SSL setup errors: {err}");
            Ok(None)
        }
    }
}

fn usage() {
    eprintln!(
        "usage: pocketrisu-server [--dist <dir>] [--port <port>] [--host <ip>] [--save <dir>] [--allow-non-loopback] [--tls-cert <file> --tls-key <file>] [--no-tls]\n\
         \n\
         --dist   serve the built frontend from <dir> (index.html, assets/, dist/)\n\
         --port   listen port (default {}, env PORT)\n\
         --host   bind address (default loopback, env HOST)\n\
         --save   save directory (default ./save)\n\
         --allow-non-loopback  allow a non-loopback --host/--bind/HOST (env POCKETRISU_ALLOW_NON_LOOPBACK=1)\n\
         --tls-cert/--tls-key  serve HTTPS with this PEM pair (default: server/node/ssl/certificate/server.{{crt,key}})\n\
         --no-tls  never enable HTTPS even when a certificate pair is present",
        pocketrisu_server::routes::DEFAULT_PORT
    );
}

fn validate_dist_dir(dist: &PathBuf) -> Result<(), String> {
    let meta = std::fs::metadata(dist).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("not a directory".into());
    }
    if !dist.join("index.html").exists() {
        return Err("missing index.html".into());
    }
    Ok(())
}