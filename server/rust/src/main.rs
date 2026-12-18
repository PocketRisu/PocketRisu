//! PocketRisu server entry: binds loopback (or HOST/PORT), serves the static
//! dist and the /api routes, shuts down gracefully.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

#[tokio::main]
async fn main() {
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
    let dist_dir = config.dist.clone();
    let addr = config.bind_addr();
    let port = addr.port();
    let save_dir = config.save.clone();
    let host = Some(addr.ip());
    if let Some(dist) = &dist_dir {
        if let Err(err) = validate_dist_dir(dist) {
            eprintln!("invalid --dist directory: {err}");
            std::process::exit(2);
        }
    }

    let shared = match pocketrisu_server::db::open_db(&save_dir) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("failed to open database: {err}");
            std::process::exit(1);
        }
    };
    let state = pocketrisu_server::state::AppState::new(Arc::new(shared), save_dir.clone(), dist_dir.clone());
    let app = pocketrisu_server::routes::build_app(state.clone());

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|err| {
            eprintln!("failed to bind: {err}");
            std::process::exit(1);
        });
    let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    state.port.store(bound_port, std::sync::atomic::Ordering::Relaxed);
    println!("listening on http://{}:{}", host.map(|h| h.to_string()).unwrap_or_else(|| "127.0.0.1".into()), bound_port);
    println!(
        "PocketRisu server listening on http://{}:{} (save dir: {})",
        host.map(|h| h.to_string()).unwrap_or_else(|| "127.0.0.1".into()),
        bound_port,
        save_dir.display()
    );

    let shutdown = {
        let state = state.clone();
        async move {
            let sig = wait_for_shutdown_signal().await;
            println!("Received {sig}, flushing pending data...");
            // server.cjs: flushPendingDb('shutdown'), then checkpointWal('TRUNCATE').
            let _ = pocketrisu_server::routes::flush_pending_db_pub(&state);
            // Flush the log buffer and checkpoint WAL before exiting.
            for (ms, level, message) in state.logs.lines.lock().unwrap().drain(..) {
                println!("[{ms} {}] {message}", level);
            }
            let _ = state.db.checkpoint_wal();
            let _ = std::io::stdout().flush();
        }
    };

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .ok();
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

fn usage() {
    eprintln!(
        "usage: pocketrisu-server [--dist <dir>] [--port <port>] [--host <ip>] [--save <dir>]\n\
         \n\
         --dist  serve the built frontend from <dir> (index.html, assets/, dist/)\n\
         --port  listen port (default {}, env PORT)\n\
         --host  bind address (default loopback, env HOST)\n\
         --save  save directory (default ./save)",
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