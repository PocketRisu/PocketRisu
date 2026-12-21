//! Shared server state.

use crate::chat_store::ChatStore;
use crate::risu_account::RisuAccountImport;
pub use crate::db::{Db, SharedDb};
use crate::manifests::ManifestStore;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use serde_json::Value;
use tokio::sync::{mpsc, Mutex as TokioMutex, Notify};

#[derive(Clone)]
pub struct SessionEntry {
    pub token: String,
    pub expires_at: u64,
}

pub struct SessionStore {
    inner: std::sync::Mutex<Inner>,
    persist_lock: std::sync::Mutex<()>,
    path: PathBuf,
}

struct Inner {
    sessions: Vec<SessionEntry>,
    dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistWarning {
    pub timestamp: u64,
    pub message: String,
    pub attempted_size: Option<usize>,
    pub source: &'static str,
}

static NEXT_SESSION_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static GLOBAL_DB_GEN: AtomicU64 = AtomicU64::new(1);

const MAX_PERSISTED_SESSIONS: usize = 256;

impl SessionStore {
    pub fn open(path: PathBuf) -> Arc<Self> {
        let now = now_ms();
        crate::db::ensure_private_file(&path);
        let sessions = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<(String, u64)>>(&s).ok())
            .map(|list| {
                let mut valid: Vec<SessionEntry> = list
                    .into_iter()
                    .filter(|(t, exp)| !t.is_empty() && *exp > now)
                    .map(|(token, expires_at)| SessionEntry { token, expires_at })
                    .collect();
                if valid.len() > MAX_PERSISTED_SESSIONS {
                    let drop_count = valid.len() - MAX_PERSISTED_SESSIONS;
                    valid.drain(0..drop_count);
                }
                Inner {
                    sessions: valid,
                    dirty: false,
                }
            })
            .unwrap_or_else(|| Inner { sessions: Vec::new(), dirty: false });
        Arc::new(Self {
            inner: std::sync::Mutex::new(sessions),
            persist_lock: std::sync::Mutex::new(()),
            path,
        })
    }

    pub fn entries(&self) -> Vec<SessionEntry> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).sessions.clone()
    }

    pub fn blocking_entries(&self) -> Vec<SessionEntry> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).sessions.clone()
    }

    pub fn get(&self, token: &str) -> Option<SessionEntry> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).sessions.iter().find(|s| s.token == token).cloned()
    }

    pub async fn touch(&self, token: &str, now_ms: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = inner.sessions.iter_mut().find(|s| s.token == token) {
            session.expires_at = now_ms + SESSION_LIFETIME_MS;
            inner.dirty = true;
        }
    }

    pub async fn replace_all(&self, sessions: Vec<SessionEntry>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sessions = sessions;
        inner.dirty = true;
        drop(inner);
        self.persist();
    }

    pub async fn set(&self, token: String, expires_at: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = inner.sessions.iter_mut().find(|s| s.token == token) {
            session.expires_at = expires_at;
        } else {
            inner.sessions.push(SessionEntry { token, expires_at });
        }
        inner.dirty = true;
        drop(inner);
        self.persist();
    }

    pub async fn add(&self, token: String) {
        let now = now_ms();
        self.set(token, now + SESSION_LIFETIME_MS).await;
    }

    pub async fn prune(&self, now_ms: u64) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.sessions.len();
        inner.sessions.retain(|s| s.expires_at > now_ms);
        inner.dirty |= inner.sessions.len() != before;
        let removed = before - inner.sessions.len();
        drop(inner);
        self.persist();
        removed
    }

    pub fn upsert_session(&self, token: String, expires_at: u64, now_ms_val: u64, max_sessions: usize) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.sessions.retain(|s| s.expires_at > now_ms_val && s.token != token);
            while inner.sessions.len() >= max_sessions.max(1) {
                inner.sessions.remove(0);
            }
            inner.sessions.push(SessionEntry { token, expires_at });
            inner.dirty = true;
        }
        self.persist();
    }

    pub fn persist(&self) {
        let _persist_guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let payload = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.dirty {
                return;
            }
            inner.dirty = false;
            serde_json::to_string(
                &inner.sessions.iter().map(|s| (s.token.clone(), s.expires_at)).collect::<Vec<_>>(),
            )
            .unwrap_or_else(|_| "[]".into())
        };
        // A transient I/O error must leave `dirty` set so the next persist
        // retries (clearing before the write keeps concurrent upserts safe).
        if !Self::write_sessions_atomic(&self.path, payload.as_bytes()) {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
        }
    }

    fn write_sessions_atomic(path: &std::path::Path, bytes: &[u8]) -> bool {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let seq = NEXT_SESSION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(
            "{}.{}.{}.tmp",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("__sessions"),
            std::process::id(),
            seq
        ));
        let write_ok = (|| -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            std::io::Write::write_all(&mut f, bytes)?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if write_ok.is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }
}

pub const SESSION_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Fixed-window rate limiter with bounded bucket storage.
pub struct RateLimiter {
    /// `key -> (count, window_start_ms, expires_at_ms)`
    buckets: Mutex<HashMap<String, (u32, u64, u64)>>,
}

const RATE_LIMITER_PRUNE_THRESHOLD: usize = 1024;
const RATE_LIMITER_HARD_CAP: usize = 16384;

impl RateLimiter {
    pub fn new() -> Self {
        Self { buckets: Mutex::new(HashMap::new()) }
    }

    pub fn hit(&self, key: &str, limit: u32, window_ms: u64) -> (bool, u64) {
        let now = now_ms();
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if !buckets.contains_key(key) && buckets.len() >= RATE_LIMITER_PRUNE_THRESHOLD {
            buckets.retain(|_, (_, _, expires_at)| *expires_at > now);
            if buckets.len() >= RATE_LIMITER_HARD_CAP {
                // Evict the oldest quarter in O(N) amortized when flooded by distinct peer IPs.
                let mut entries: Vec<(u64, String)> = buckets
                    .iter()
                    .map(|(k, (_, _, exp))| (*exp, k.clone()))
                    .collect();
                let evict = entries.len().clamp(1, RATE_LIMITER_HARD_CAP / 4);
                if evict < entries.len() {
                    entries.select_nth_unstable_by_key(evict, |(exp, _)| *exp);
                }
                for (_, oldest_key) in entries.into_iter().take(evict) {
                    buckets.remove(&oldest_key);
                }
            }
        }
        let (count, window_start, expires_at) =
            buckets.entry(key.to_string()).or_insert((0, now, now.saturating_add(window_ms)));
        if now >= *window_start + window_ms {
            *window_start = now;
            *expires_at = now.saturating_add(window_ms);
            *count = 0;
        } else {
            *expires_at = (*window_start).saturating_add(window_ms);
        }
        *count += 1;
        let allowed = *count <= limit;
        let reset_at = *window_start + window_ms;
        (allowed, reset_at)
    }

    pub fn reset(&self, key: &str) {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }

    pub fn refund(&self, key: &str) {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((count, _, _)) = buckets.get_mut(key) {
            if *count > 0 {
                *count -= 1;
            }
        }
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

pub struct DbCache {
    pub loaded: bool,
    pub hash: u32,
    pub db: Option<Arc<Value>>,
    pub updated_at: i64,
    pub etag: String,
    pub chunked: bool,
    pub persist_queued: bool,
    pub persisting: Option<tokio::task::AbortHandle>,
    pub persist_timer_gen: u64,
    pub flushing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub write_seq: u64,
    pub persisted_seq: u64,
    pub last_persist_failure: Option<PersistWarning>,
    /// Patch-cache identity: bumped whenever `db` is swapped for another
    /// document (patch-hash-cache.cjs keys its state on the root object).
    pub gen: u64,
    pub reported_unlisted: std::collections::HashSet<(String, String)>,
}

impl DbCache {
    /// Swap the document and retire the patch cache's per-key state.
    pub fn set_db(&mut self, db: Value) {
        self.set_db_arc(Arc::new(db));
    }

    pub fn set_db_arc(&mut self, db: Arc<Value>) {
        self.db = Some(db);
        self.gen = GLOBAL_DB_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn new() -> Self {
        Self {
            loaded: false,
            hash: 0,
            db: None,
            updated_at: -1,
            etag: String::new(),
            chunked: false,
            persist_queued: false,
            persisting: None,
            persist_timer_gen: 0,
            flushing: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            write_seq: 0,
            persisted_seq: 0,
            last_persist_failure: None,
            gen: GLOBAL_DB_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            reported_unlisted: Default::default(),
        }
    }
}

impl Default for DbCache {
    fn default() -> Self {
        Self::new()
    }
}

pub type DbCacheState = std::sync::Mutex<DbCache>;

pub struct PendingSend {
    pub count: u32,
    pub started_at: u64,
    pub timer: Option<tokio::task::JoinHandle<()>>,
}

pub struct ModelJobHandle {
    pub status: AtomicU8,
    pub size: AtomicU64,
    pub abort: tokio_util::sync::CancellationToken,
    pub updated_at: AtomicU64,
    pub notify: Arc<Notify>,
}

pub struct LogBuffer {
    pub lines: Mutex<std::collections::VecDeque<(u64, String, String)>>,
    pub notify: Arc<Notify>,
}

pub struct RequestLogStore {
    pub db: SharedDb,
    pub logger: Arc<LogBuffer>,
    pub platform: String,
}

pub struct AppState {
    pub db: SharedDb,
    pub save_dir: PathBuf,
    pub dist_dir: Option<PathBuf>,
    pub backups_dir: PathBuf,
    pub default_inlay_dir: PathBuf,
    pub inlay_dir_config: std::sync::RwLock<PathBuf>,
    pub client_password: Mutex<Option<String>>,
    /// One-time enrollment code printed at boot while no password exists
    /// (server.cjs setupCode / setupCodeExpiresAt).
    pub setup_code: Mutex<Option<(String, u64)>>,
    pub jwt_secret: Mutex<String>,
    pub instance_id: Mutex<String>,
    pub sessions: Arc<SessionStore>,
    pub rate_limiters: RateLimiter,
    pub chat_store: ChatStore,
    pub manifests: ManifestStore,
    pub db_cache: DbCacheState,
    pub db_etag_counter: AtomicUsize,
    pub pending_sends: TokioMutex<HashMap<String, PendingSend>>,
    pub model_jobs: ModelJobStore,
    pub proxy_jobs: ProxyJobStore,
    pub account_import: Arc<RisuAccountImport>,
    pub request_logs: RequestLogStore,
    pub logs: LogBuffer,
    pub log_level: AtomicU8,
    pub started_at_ms: u64,
    pub client: reqwest::Client,
    pub tunnel_child: TokioMutex<Option<tokio::process::Child>>,
    pub tunnel_url: TokioMutex<Option<String>>,
    pub patch_lock: Arc<TokioMutex<()>>,
    pub persist_serialize: Mutex<()>,
    pub snapshot_last_ms: AtomicU64,
    pub port: std::sync::atomic::AtomicU16,
    pub session_lock: Arc<crate::session_lock::SessionLock>,
    pub backups_dir_config: TokioMutex<Option<String>>,
    pub patch_cache: TokioMutex<crate::patch::PatchCache>,
    pub db_etag: std::sync::Mutex<Option<String>>,
    pub import_in_progress: AtomicBool,
    pub inlay_compress: AtomicBool,
    pub server_backup_in_progress: AtomicBool,
    pub inlay_path_change_in_progress: AtomicBool,
    pub supporters_cache: TokioMutex<(u64, Option<Value>)>,
    pub proxy_http: reqwest::Client,
    pub log_store: Arc<crate::logs::LogStore>,
    pub request_log_store: crate::request_logs::RequestLogs,
    pub tunnel_status: AtomicU8,
    pub tunnel_error: TokioMutex<Option<String>>,
    pub tunnel_lock: TokioMutex<()>,
    pub tunnel_gen: AtomicU64,
    /// Duration of the last successful debounced database write (server.cjs
    /// lastDbPersistMs), reported in /api/patch timings. -1 = never persisted.
    pub last_db_persist_ms: AtomicI64,
    /// True when the listener serves HTTPS (tls.rs acceptor); the cloudflared
    /// tunnel must then use --no-tls-verify and an https:// URL (server.cjs activeHttpsMode).
    pub is_https: AtomicBool,
    /// Actual bound IP recorded after listener bind (used by `lan_urls`).
    pub bound_host: Mutex<Option<std::net::IpAddr>>,
    /// Cached trusted local-network origins keyed by `(db_cache.gen, self_port)`.
    pub local_origins_cache: Mutex<Option<LocalOriginsCacheEntry>>,
    /// Cached Sionyw hub OAuth access token `(token, expires_at_ms)`.
    pub sionyw_token_cache: TokioMutex<Option<(String, u64)>>,
    /// Bounds concurrent cold-cache WebP thumbnail decodes/encodes.
    pub inlay_thumb_semaphore: Arc<tokio::sync::Semaphore>,
}

pub type LocalOriginsCacheEntry = (u64, u16, Arc<std::collections::HashSet<String>>);

pub struct ModelJobStore {
    pub db: Mutex<rusqlite::Connection>,
    pub map: Mutex<HashMap<String, Arc<ModelJobHandle>>>,
    pub journal_dir: PathBuf,
    pub cleanup: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

pub struct ProxyJobStore {
    pub jobs: TokioMutex<Vec<Arc<ProxyJob>>>,
}

pub struct ProxyJobInner {
    pub clients: Vec<mpsc::Sender<String>>,
    pub events: Vec<String>,
    pub bytes: u64,
}

pub struct ProxyJob {
    pub id: String,
    pub target: String,
    pub kind: String,
    pub created_at: u64,
    pub updated_at: AtomicU64,
    pub cleanup_at: AtomicU64,
    pub timeout_ms: u64,
    pub heartbeat_sec: u64,
    pub state: AtomicU8,
    pub bytes: AtomicU64,
    pub notify: Arc<Notify>,
    pub abort: tokio_util::sync::CancellationToken,
    pub inner: TokioMutex<ProxyJobInner>,
    pub done: Arc<Notify>,
}

fn open_model_jobs_conn(save_dir: &std::path::Path) -> Mutex<rusqlite::Connection> {
    let _ = std::fs::create_dir_all(save_dir);
    let path = save_dir.join("model-jobs.db");
    let conn = match rusqlite::Connection::open(&path) {
        Ok(conn) => conn,
        Err(err) => {
            // Jobs would silently vanish on restart; say so loudly.
            eprintln!("[model-jobs] failed to open {}: {err}; falling back to an in-memory database", path.display());
            rusqlite::Connection::open_in_memory().expect("in-memory sqlite")
        }
    };
    let _ = conn.execute_batch(
        "PRAGMA auto_vacuum = INCREMENTAL; \
         PRAGMA journal_mode = WAL; \
         PRAGMA synchronous = NORMAL; \
         PRAGMA busy_timeout = 5000; \
         PRAGMA journal_size_limit = 67108864;",
    );
    crate::db::ensure_private_sqlite_files(&path);
    Mutex::new(conn)
}

/// Installs the `ring` rustls `CryptoProvider` as the process default if none is
/// installed yet. Required because `reqwest` uses `rustls-no-provider` to reuse
/// the existing `ring` dependency instead of pulling in `aws-lc-rs`.
pub fn ensure_rustls_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // rustls 0.23.48 marked ring::default_provider deprecated because ring
        // lacks post-quantum key exchange; keep ring intentionally to avoid aws-lc-rs.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// Builds a `rustls::ClientConfig` backed by the `ring` crypto provider and
/// bundled Mozilla (`webpki-roots`) root CAs, advertising HTTP/1.1 ALPN
/// (matching our `reqwest` feature set, which omits `http2`).
///
/// Used on `target_os = "android"` (e.g. standalone Termux `pocketrisu-server`),
/// where `reqwest 0.13`'s default `rustls-platform-verifier` panics without JVM
/// initialization.
pub fn build_webpki_rustls_client_config() -> rustls::ClientConfig {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // rustls 0.23.48 marked ring::default_provider deprecated because ring
    // lacks post-quantum key exchange; keep ring intentionally to avoid aws-lc-rs.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("failed to configure rustls protocol versions")
        .with_root_certificates(root_store)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

/// Applies process-wide rustls provider setup and platform-appropriate outbound
/// TLS configuration to a `reqwest::ClientBuilder`.
///
/// On Android (standalone Termux binary with no JVM), preconfigures `rustls`
/// with `webpki-roots` so `reqwest 0.13` never invokes `rustls-platform-verifier`'s
/// JNI-dependent Android verifier. On non-Android targets, leaves `builder`
/// unchanged so desktop OS trust stores continue to be used.
pub fn configure_outbound_tls(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    ensure_rustls_crypto_provider();
    #[cfg(target_os = "android")]
    {
        builder.tls_backend_preconfigured(build_webpki_rustls_client_config())
    }
    #[cfg(not(target_os = "android"))]
    {
        builder
    }
}

impl AppState {
    pub fn new(db: SharedDb, save_dir: PathBuf, dist_dir: Option<PathBuf>) -> Arc<Self> {
        ensure_rustls_crypto_provider();
        // server.cjs: default backups dir is <cwd>/backups, overridable by the
        // kv config key written by /api/backup/server/path.
        let default_backups_dir = std::env::current_dir().unwrap_or_else(|_| save_dir.clone()).join("backups");
        let cwd = std::env::current_dir().unwrap_or_else(|_| save_dir.clone());
        let backup_roots_env = std::env::var("POCKETRISU_ALLOWED_BACKUP_ROOTS").ok();
        let configured_backup_path = db
            .kv_get("config/server-backup-path")
            .map(|v| String::from_utf8_lossy(&v).trim().to_string())
            .filter(|v| !v.is_empty())
            // server.cjs readBackupsDirConfig: a tampered or stale value must
            // not redirect backups outside allowed roots or into app-managed dirs.
            .and_then(|v| {
                crate::path_guard::validate_backup_dir_path(
                    &v,
                    &cwd,
                    backup_roots_env.as_deref(),
                    Some(&save_dir),
                )
                .ok()
                .map(|(p, _)| p.to_string_lossy().into_owned())
            });
        let active_backups_dir = configured_backup_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| default_backups_dir.clone());
        let default_inlay_dir = crate::inlay::default_inlay_dir(&save_dir);
        let inlay_roots_env = std::env::var("POCKETRISU_ALLOWED_INLAY_ROOTS").ok();
        let configured_inlay_path = db
            .kv_get("config/inlay-dir-path")
            .map(|v| String::from_utf8_lossy(&v).trim().to_string())
            .filter(|v| !v.is_empty())
            .and_then(|v| {
                let validated = crate::path_guard::validate_inlay_dir_path(
                    &v,
                    &cwd,
                    &default_inlay_dir,
                    inlay_roots_env.as_deref(),
                    &save_dir,
                )
                .ok()
                .map(|(p, _)| p);
                let ok_path = validated.filter(|p| {
                    !crate::path_guard::paths_overlap(p, &active_backups_dir)
                        && !crate::path_guard::same_real_path(p, &default_inlay_dir)
                        && !std::fs::symlink_metadata(p)
                            .map(|m| m.file_type().is_symlink() || !m.is_dir())
                            .unwrap_or(false)
                });
                if ok_path.is_none() {
                    eprintln!("[inlays] Ignoring invalid configured inlay directory '{v}'; using default {}", default_inlay_dir.display());
                }
                ok_path
            });
        let active_inlay_dir = match configured_inlay_path {
            Some(path) => {
                if let Err(err) = std::fs::create_dir_all(&path) {
                    eprintln!("[inlays] Failed to create configured inlay directory '{}': {err}; falling back to default {}", path.display(), default_inlay_dir.display());
                    default_inlay_dir.clone()
                } else {
                    let _ = std::fs::write(save_dir.join("__inlay_path"), path.to_string_lossy().as_bytes());
                    path
                }
            }
            None => {
                if db.kv_get("config/inlay-dir-path").is_none() {
                    let _ = std::fs::remove_file(save_dir.join("__inlay_path"));
                }
                default_inlay_dir.clone()
            }
        };
        let logs_dir = save_dir.join("logs");
        let _ = std::fs::create_dir_all(&active_backups_dir);
        let _ = std::fs::create_dir_all(&logs_dir);
        crate::db::ensure_private_dir(&logs_dir);
        let model_dir = save_dir.join("model-jobs");
        let _ = std::fs::create_dir_all(&model_dir);
        crate::db::ensure_private_dir(&model_dir);
        // server.cjs 1706-1708: with no client password, mint a one-time setup
        // code (32 random bytes hex) valid for 15 minutes and announce it.
        crate::db::ensure_private_file(&save_dir.join("__password"));
        crate::db::ensure_private_file(&save_dir.join("__jwt_secret"));
        let client_password = db
            .kv_get("clientPassword")
            .and_then(|v| String::from_utf8(v).ok())
            .or_else(|| std::fs::read_to_string(save_dir.join("__password")).ok());
        let setup_code = Mutex::new(if client_password.is_none() {
            let code = random_hex(32);
            eprintln!("[Setup] Initial setup code (valid for 15 minutes): {code}");
            Some((code, now_ms() + 15 * 60 * 1000))
        } else {
            None
        });
        // server.cjs 1716-1735: jwt secret and instance id live in save_dir
        // files first (0o600), with the legacy KV keys as fallback/persist.
        let jwt_secret = read_secret_file(&save_dir, "__jwt_secret")
            .or_else(|| {
                db.kv_get("jwtSecret")
                    .and_then(|v| String::from_utf8(v).ok())
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| v.trim().to_string())
            })
            .unwrap_or_else(|| {
                let secret = random_hex(64);
                let _ = write_private_file_new(&save_dir.join("__jwt_secret"), secret.as_bytes());
                secret
            });
        let instance_id = read_secret_file(&save_dir, "__instance_id")
            .or_else(|| {
                db.kv_get("instanceId")
                    .and_then(|v| String::from_utf8(v).ok())
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| v.trim().to_string())
            })
            .unwrap_or_else(|| {
                let id = uuid::Uuid::new_v4().to_string();
                let _ = std::fs::write(save_dir.join("__instance_id"), &id);
                id
            });
        let state = Arc::new(AppState {
            db: db.clone(),
            save_dir: save_dir.clone(),
            dist_dir,
            backups_dir: default_backups_dir.clone(),
            default_inlay_dir,
            inlay_dir_config: std::sync::RwLock::new(active_inlay_dir),
            client_password: Mutex::new(client_password),
            setup_code,
            jwt_secret: Mutex::new(jwt_secret),
            instance_id: Mutex::new(instance_id),
            sessions: SessionStore::open(save_dir.join("__sessions")),
            rate_limiters: RateLimiter::new(),
            chat_store: ChatStore::new(),
            manifests: ManifestStore::new(db.clone()),
            db_cache: std::sync::Mutex::new(DbCache::new()),
            db_etag_counter: AtomicUsize::new(0),
            pending_sends: TokioMutex::new(HashMap::new()),
            model_jobs: ModelJobStore {
                db: open_model_jobs_conn(&save_dir),
                map: Mutex::new(HashMap::new()),
                journal_dir: model_dir,
                cleanup: Mutex::new(None),
            },
            proxy_jobs: ProxyJobStore {
                jobs: TokioMutex::new(Vec::new()),
            },
            account_import: RisuAccountImport::new(&save_dir),
            request_logs: RequestLogStore {
                db: db.clone(),
                logger: Arc::new(LogBuffer {
                    lines: Mutex::new(std::collections::VecDeque::new()),
                    notify: Arc::new(Notify::new()),
                }),
                platform: std::env::var("POCKETRISU_PLATFORM").unwrap_or_else(|_| "unknown".into()),
            },
            logs: LogBuffer {
                lines: Mutex::new(std::collections::VecDeque::new()),
                notify: Arc::new(Notify::new()),
            },
            log_level: AtomicU8::new(2),
            started_at_ms: now_ms(),
            client: configure_outbound_tls(
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(std::time::Duration::from_secs(15))
                    .timeout(std::time::Duration::from_secs(60)),
            )
            .build()
            .expect("failed to build reqwest client"),
            tunnel_child: TokioMutex::new(None),
            tunnel_url: TokioMutex::new(None),
            patch_lock: Arc::new(TokioMutex::new(())),
            persist_serialize: Mutex::new(()),
            snapshot_last_ms: AtomicU64::new(0),
            port: std::sync::atomic::AtomicU16::new(0),
            session_lock: crate::session_lock::SessionLock::new(db.clone()),
            backups_dir_config: TokioMutex::new(configured_backup_path),
            patch_cache: TokioMutex::new(crate::patch::PatchCache::new()),
            db_etag: std::sync::Mutex::new(None),
            import_in_progress: AtomicBool::new(false),
            inlay_compress: AtomicBool::new(false),
            server_backup_in_progress: AtomicBool::new(false),
            inlay_path_change_in_progress: AtomicBool::new(false),
            supporters_cache: TokioMutex::new((0, None)),
            proxy_http: configure_outbound_tls(
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none()),
            )
            .build()
            .expect("failed to build proxy reqwest client"),
            log_store: Arc::new(
                crate::logs::LogStore::open(&save_dir).unwrap_or_else(|_| {
                    let dir = save_dir.join("logs");
                    let _ = std::fs::create_dir_all(&dir);
                    crate::logs::LogStore::open(&save_dir).unwrap()
                }),
            ),
            request_log_store: crate::request_logs::RequestLogs::open(&save_dir).unwrap_or_else(|_| {
                panic!("request-logs open failed")
            }),
            tunnel_status: AtomicU8::new(0),
            tunnel_error: TokioMutex::new(None),
            tunnel_lock: TokioMutex::new(()),
            tunnel_gen: AtomicU64::new(0),
            last_db_persist_ms: AtomicI64::new(-1),
            is_https: AtomicBool::new(false),
            bound_host: Mutex::new(None),
            local_origins_cache: Mutex::new(None),
            sionyw_token_cache: TokioMutex::new(None),
            inlay_thumb_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
        });
        // Ensure persistent identifiers.
        if db.kv_get("jwtSecret").is_none() {
            let secret = state.jwt_secret.lock().unwrap().clone();
            let _ = db.kv_set("jwtSecret", secret.as_bytes());
        }
        if db.kv_get("instanceId").is_none() {
            let id = state.instance_id.lock().unwrap().clone();
            let _ = db.kv_set("instanceId", id.as_bytes());
        }
        let _ = default_backups_dir;
        let _ = logs_dir;
        crate::model_jobs::init(&state);
        state.account_import.set_state(state.clone());
        state
    }

    pub fn next_etag(&self) -> String {
        format!("v{}-{}", self.db_etag_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst), now_ms())
    }

    pub fn inlay_dir(&self) -> PathBuf {
        self.inlay_dir_config.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Lowercase hex of `bytes` random bytes (crypto.randomBytes(n).toString('hex')).
pub fn random_hex(bytes: usize) -> String {
    use rand::TryRng;
    let mut buf = vec![0u8; bytes];
    rand::rngs::SysRng
        .try_fill_bytes(&mut buf)
        .expect("OS CSPRNG unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read a secret file (trimmed); None when missing or blank.
fn read_secret_file(save_dir: &std::path::Path, name: &str) -> Option<String> {
    std::fs::read_to_string(save_dir.join(name))
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Create a file exclusively with 0o600 on Unix (writeFileSync flag 'wx').
pub fn write_private_file_new(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    std::io::Write::write_all(&mut file, bytes)
}

pub fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

pub fn day_key(now: SystemTime) -> String {
    // Local-time YYYY-MM-DD like the Node backend's localDayKey.
    let ts = jiff::Timestamp::try_from(now).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    day_key_in_tz(ts, jiff::tz::TimeZone::system())
}

fn day_key_in_tz(ts: jiff::Timestamp, tz: jiff::tz::TimeZone) -> String {
    ts.to_zoned(tz).strftime("%Y-%m-%d").to_string()
}

pub fn day_key_ms(ms: u64) -> String {
    let when = UNIX_EPOCH + std::time::Duration::from_millis(ms);
    day_key(when)
}

pub fn write_log(
    state: &AppState,
    level: u8,
    message: &str,
) {
    let now = now_ms();
    // Persist to logs.db (never risuai.db KV — that polluted every save).
    let level_name = match level {
        4 => "error",
        3 => "warning",
        _ => "info",
    };
    let trimmed = message.trim_matches('\n');
    state.log_store.add_server_log(level_name, trimmed);
    let masked = crate::logs::mask_sensitive(message);
    let mut lines = state.logs.lines.lock().unwrap_or_else(|e| e.into_inner());
    lines.push_back((now, format!("{:02}", level), masked.clone()));
    while lines.len() > 4000 {
        lines.pop_front();
    }
    drop(lines);
    state.logs.notify.notify_one();
    if level >= state.log_level.load(std::sync::atomic::Ordering::SeqCst) {
        println!("[{} {}] {masked}", format_level(level), masked.lines().next().unwrap_or(""));
    }
}

pub fn format_level(level: u8) -> &'static str {
    match level {
        0 => "TRACE",
        1 => "DEBUG",
        2 => "INFO",
        3 => "WARN",
        4 => "ERROR",
        _ => "LOG",
    }
}

pub type SharedState = Arc<AppState>;

pub fn binary_or_json(v: Value) -> Vec<u8> {
    if let Some(b) = crate::hash::as_bin(&v) {
        b
    } else {
        serde_json::to_vec(&v).unwrap()
    }
}

pub fn db_or_null(state: &AppState) -> Option<Value> {
    state.db.kv_get(crate::db::DB_BLOB_KEY).and_then(|v| serde_json::from_slice(&v).ok())
}

pub fn write_db(state: &AppState, value: &Value) -> rusqlite::Result<()> {
    state.db.kv_set(crate::db::DB_BLOB_KEY, &serde_json::to_vec(value).unwrap())
}

pub fn parse_bool(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s == "true" || s == "1",
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_key_in_tz_respects_local_offset_boundaries() {
        // 2026-12-19T15:30:00Z -> +09:00 is 2026-12-20, UTC is 2026-12-19
        let ts: jiff::Timestamp = "2026-12-19T15:30:00Z".parse().unwrap();
        let kst = jiff::tz::TimeZone::fixed(jiff::tz::offset(9));
        let utc = jiff::tz::TimeZone::UTC;
        assert_eq!(day_key_in_tz(ts, kst), "2026-12-20");
        assert_eq!(day_key_in_tz(ts, utc.clone()), "2026-12-19");

        // 2026-12-19T02:30:00Z -> -05:00 is 2026-12-18
        let early: jiff::Timestamp = "2026-12-19T02:30:00Z".parse().unwrap();
        let est = jiff::tz::TimeZone::fixed(jiff::tz::offset(-5));
        assert_eq!(day_key_in_tz(early, est), "2026-12-18");

        // Leap day formatting
        let leap: jiff::Timestamp = "2024-02-29T12:00:00Z".parse().unwrap();
        assert_eq!(day_key_in_tz(leap, utc), "2024-02-29");
    }

    #[test]
    fn day_key_and_day_key_ms_format_yyyy_mm_dd() {
        let now = SystemTime::now();
        let ms = now.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let from_time = day_key(now);
        let from_ms = day_key_ms(ms);
        assert_eq!(from_time, from_ms);
        let re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap();
        assert!(re.is_match(&from_time), "unexpected day_key format: {from_time}");
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reqwest_client_builder_succeeds_with_ring_provider() {
        ensure_rustls_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());

        let default_client = configure_outbound_tls(reqwest::Client::builder()).build();
        assert!(default_client.is_ok(), "default reqwest client build failed: {:?}", default_client.err());

        let no_redirect_client = configure_outbound_tls(
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
        )
        .build();
        assert!(
            no_redirect_client.is_ok(),
            "no-redirect reqwest client build failed: {:?}",
            no_redirect_client.err()
        );
    }

    #[test]
    fn preconfigured_webpki_rustls_client_builds_cleanly() {
        let tls_config = build_webpki_rustls_client_config();
        assert_eq!(tls_config.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .tls_backend_preconfigured(tls_config)
            .build();
        assert!(
            client.is_ok(),
            "preconfigured webpki rustls reqwest client build failed: {:?}",
            client.err()
        );
        let client = client.unwrap();
        assert!(client.get("https://127.0.0.1/").build().is_ok());
    }

    #[test]
    fn app_state_initializes_http_clients_without_panic() {
        let dir = TempDir::new("prust-state-init");
        let db = Arc::new(crate::db::open_db(&dir.0).unwrap());
        let state = AppState::new(db, dir.0.clone(), None);
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        assert!(state.client.get("https://127.0.0.1/").build().is_ok());
        assert!(state.proxy_http.get("https://127.0.0.1/").build().is_ok());
    }
}