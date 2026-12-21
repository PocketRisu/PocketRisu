//! Client/server log persistence (logs.cjs): SQLite `logs` table with masking,
//! batching and rotation, plus the server-side logger facade.

use regex::Regex;
use rusqlite::params;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

const MAX_ROWS: i64 = 5000;
const MAX_DESCRIPTION_BYTES: usize = 10 * 1024;
const MAX_BATCH_SIZE: usize = 1000;
const ROTATE_EVERY_N_ROWS: i64 = 100;
const BACKGROUND_SOURCES: [&str; 4] = ["console", "uncaught", "promise", "express"];

struct LogStoreInner {
    conn: rusqlite::Connection,
    inserted_since_rotate: i64,
}

pub struct LogStore {
    inner: Mutex<LogStoreInner>,
}

fn lock_inner(m: &Mutex<LogStoreInner>) -> std::sync::MutexGuard<'_, LogStoreInner> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Pattern {
    re: Regex,
    replacement: &'static str,
}

fn patterns() -> &'static Vec<Pattern> {
    static PATTERNS: OnceLock<Vec<Pattern>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            Pattern { re: Regex::new(r"eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+").unwrap(), replacement: "[REDACTED_JWT]" },
            Pattern { re: Regex::new(r#"(?i)\"((?:x-)?api[-_]?key|risu[-_]?auth)\"\s*:\s*\"[^\"]*\""#).unwrap(), replacement: "\"$1\":\"[REDACTED_API_KEY]\"" },
            Pattern { re: Regex::new(r#"(?i)\"authorization\"\s*:\s*\"[^\"]*\""#).unwrap(), replacement: "\"authorization\":\"[REDACTED_TOKEN]\"" },
            Pattern { re: Regex::new(r"(?i)Bearer\s+[A-Za-z0-9_.\-+/=]{10,}").unwrap(), replacement: "Bearer [REDACTED_TOKEN]" },
            Pattern { re: Regex::new(r#"(?i)([?&](?:api[-_]?key|key|token|access[-_]?token|auth(?:[-_]?key)?|risu[-_]?auth|sig|signature)=)[^&#\s\"'<>]+"#).unwrap(), replacement: "$1[REDACTED_API_KEY]" },
            Pattern { re: Regex::new(r"(?i)((?:Authorization|risu[-_]?auth)\s*[:=]\s*)[^\s,;)}{&#]+").unwrap(), replacement: "$1[REDACTED_TOKEN]" },
            Pattern { re: Regex::new(r#"(?i)((?:x-goog-|x-)?api[-_]?key\s*[:=]\s*)['\"]?[^'\"\s,;)}{&#]+"#).unwrap(), replacement: "$1[REDACTED_API_KEY]" },
            Pattern { re: Regex::new(r#"(?i)\"(x-goog-api-key|x-goog-iam-authorization-token)\"\s*:\s*\"[^\"]*\""#).unwrap(), replacement: "\"$1\":\"[REDACTED_API_KEY]\"" },
            Pattern { re: Regex::new(r#"(?i)\"(x-amz-security-token|x-amz-credential|x-amz-signature)\"\s*:\s*\"[^\"]*\""#).unwrap(), replacement: "\"$1\":\"[REDACTED_TOKEN]\"" },
            Pattern { re: Regex::new(r#"(?i)\"(cookie|set-cookie)\"\s*:\s*\"[^\"]*\""#).unwrap(), replacement: "\"$1\":\"[REDACTED_COOKIE]\"" },
            Pattern { re: Regex::new(r#"(?i)\b((?:__Host-|__Secure-)?(?:[a-z0-9_-]+-)?risu-session=)[^;\s"'<>]+"#).unwrap(), replacement: "${1}[REDACTED_COOKIE]" },
            Pattern { re: Regex::new(r#"(?im)(^\s*(?:Cookie|Set-Cookie)\s*:\s*)[^\r\n]+"#).unwrap(), replacement: "${1}[REDACTED_COOKIE]" },
            Pattern { re: Regex::new(r#"(?i)\"([a-z0-9_-]*(?:secret|password|passwd|private[-_]?key|access[-_]?token|refresh[-_]?token|auth[-_]?key|session[-_]?key|setup[-_]?code))\"\s*:\s*\"[^\"]*\""#).unwrap(), replacement: "\"$1\":\"[REDACTED]\"" },
            Pattern { re: Regex::new(r"ya29\.[A-Za-z0-9_\-]{20,}").unwrap(), replacement: "[REDACTED_TOKEN]" },
            Pattern { re: Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----").unwrap(), replacement: "[REDACTED_PRIVATE_KEY]" },
            Pattern { re: Regex::new(r"sk-ant-[A-Za-z0-9_\-]{20,}").unwrap(), replacement: "[REDACTED_API_KEY]" },
            Pattern { re: Regex::new(r"AIza[0-9A-Za-z_\-]{35}").unwrap(), replacement: "[REDACTED_API_KEY]" },
            Pattern { re: Regex::new(r"sk-[A-Za-z0-9_\-]{20,}").unwrap(), replacement: "[REDACTED_API_KEY]" },
            Pattern { re: Regex::new(r#"(?i)([?&](?:api[-_]?key|key|token|access_token|auth)=)[^&\s\"'<>]+"#).unwrap(), replacement: "$1[REDACTED_API_KEY]" },
        ]
    })
}

pub fn mask_sensitive(value: &str) -> String {
    let mut out = value.to_string();
    for pattern in patterns() {
        out = pattern.re.replace_all(&out, pattern.replacement).into_owned();
    }
    out
}

fn truncate(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    // Cut at a char boundary, then append the marker.
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[truncated]", &value[..end])
}

fn js_string_slice(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

pub struct LogEntry {
    pub timestamp: u64,
    pub level: String,
    pub origin: String,
    pub message: String,
    pub description: Option<String>,
    pub source: Option<String>,
    pub count: i64,
    pub platform: Option<String>,
    pub client_id: Option<String>,
    pub user_agent: Option<String>,
}

impl LogStore {
    pub fn open(save_dir: &std::path::Path) -> rusqlite::Result<Self> {
        let _ = std::fs::create_dir_all(save_dir);
        let conn = rusqlite::Connection::open(save_dir.join("logs.db"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA journal_size_limit = 67108864;
             PRAGMA auto_vacuum = INCREMENTAL;",
        )?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                level TEXT NOT NULL,
                origin TEXT NOT NULL,
                message TEXT NOT NULL,
                description TEXT,
                source TEXT,
                count INTEGER NOT NULL DEFAULT 1,
                platform TEXT,
                client_id TEXT,
                user_agent TEXT
            )",
            [],
        )?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_logs_timestamp ON logs(timestamp DESC)", [])?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_logs_level ON logs(level)", [])?;
        Self::rotate_conn(&conn)?;
        crate::db::ensure_private_sqlite_files(&save_dir.join("logs.db"));
        Ok(Self {
            inner: Mutex::new(LogStoreInner {
                conn,
                inserted_since_rotate: 0,
            }),
        })
    }

    fn rotate_conn(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
        let deleted = conn.execute(
            "DELETE FROM logs WHERE id NOT IN (SELECT id FROM logs ORDER BY id DESC LIMIT ?)",
            params![MAX_ROWS],
        )?;
        if deleted > 0 {
            let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
        }
        Ok(())
    }

    pub fn checkpoint_wal(&self) -> rusqlite::Result<()> {
        let guard = lock_inner(&self.inner);
        let out = guard.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        if let Some(path) = guard.conn.path() {
            crate::db::ensure_private_sqlite_files(std::path::Path::new(path));
        }
        out
    }

    fn maybe_rotate_locked(inner: &mut LogStoreInner) -> rusqlite::Result<()> {
        if inner.inserted_since_rotate < ROTATE_EVERY_N_ROWS {
            return Ok(());
        }
        inner.inserted_since_rotate = 0;
        Self::rotate_conn(&inner.conn)
    }

    pub fn add_log(&self, entry: LogEntry) {
        let mut inner = lock_inner(&self.inner);
        if inner
            .conn
            .execute(
                "INSERT INTO logs (timestamp, level, origin, message, description, source, count, platform, client_id, user_agent)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    entry.timestamp as i64,
                    entry.level,
                    entry.origin,
                    entry.message,
                    entry.description,
                    entry.source,
                    entry.count,
                    entry.platform,
                    entry.client_id,
                    entry.user_agent,
                ],
            )
            .is_ok()
        {
            inner.inserted_since_rotate += 1;
            let _ = Self::maybe_rotate_locked(&mut inner);
        }
    }

    /// Server-side logger entry (state::write_log): masked + truncated via the
    /// same prepare path as client batches, never fails or blocks callers.
    pub fn add_server_log(&self, level: &str, message: &str) {
        let entry = prepare_entry(&json!({
            "timestamp": crate::state::now_ms(),
            "level": level,
            "origin": "server",
            "message": message,
            "source": "server",
        }));
        self.add_log(entry);
    }

    pub fn add_log_batch(&self, entries: &[Value]) -> rusqlite::Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let capped = if entries.len() > MAX_BATCH_SIZE { &entries[entries.len() - MAX_BATCH_SIZE..] } else { entries };
        let prepared: Vec<LogEntry> = capped.iter().map(prepare_entry).collect();
        let mut inner = lock_inner(&self.inner);
        {
            let tx = inner.conn.transaction()?;
            for entry in &prepared {
                tx.execute(
                    "INSERT INTO logs (timestamp, level, origin, message, description, source, count, platform, client_id, user_agent)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    params![
                        entry.timestamp as i64,
                        entry.level,
                        entry.origin,
                        entry.message,
                        entry.description,
                        entry.source,
                        entry.count,
                        entry.platform,
                        entry.client_id,
                        entry.user_agent,
                    ],
                )?;
            }
            tx.commit()?;
        }
        let n = prepared.len();
        inner.inserted_since_rotate += n as i64;
        let _ = Self::maybe_rotate_locked(&mut inner);
        Ok(n)
    }

    pub fn clear(&self) -> rusqlite::Result<()> {
        let mut inner = lock_inner(&self.inner);
        inner.conn.execute("DELETE FROM logs", [])?;
        inner.inserted_since_rotate = 0;
        let _ = inner.conn.execute_batch("PRAGMA incremental_vacuum;");
        Ok(())
    }
}

fn prepare_entry(entry: &Value) -> LogEntry {
    let timestamp = entry
        .get("timestamp")
        .and_then(|v| v.as_f64())
        .filter(|f| f.is_finite() && (0.0..=8.64e15).contains(f))
        .map(|f| f as u64)
        .unwrap_or_else(crate::state::now_ms);
    let level_raw = entry.get("level").and_then(|v| v.as_str()).unwrap_or("info");
    let level = if matches!(level_raw, "error" | "warning" | "info") { level_raw.to_string() } else { "info".to_string() };
    let origin = if entry.get("origin").and_then(|v| v.as_str()) == Some("server") { "server" } else { "client" };
    let message_raw = entry
        .get("message")
        .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
        .unwrap_or_default();
    let message = mask_sensitive(&js_string_slice(&message_raw, 4000));
    let message = js_string_slice(&message, 1000);
    let description = entry.get("description").and_then(|v| v.as_str()).map(|d| {
        let d = js_string_slice(&mask_sensitive(&js_string_slice(d, MAX_DESCRIPTION_BYTES * 2)), MAX_DESCRIPTION_BYTES * 2);
        truncate(&d, MAX_DESCRIPTION_BYTES)
    });
    let source = entry.get("source").and_then(|v| v.as_str()).map(|s| js_string_slice(s, 64));
    let count = entry
        .get("count")
        .and_then(|v| v.as_i64())
        .filter(|c| *c > 0)
        .unwrap_or(1);
    let platform = entry.get("platform").and_then(|v| v.as_str()).map(|s| js_string_slice(s, 128));
    let client_id = entry.get("clientId").and_then(|v| v.as_str()).map(|s| js_string_slice(s, 64));
    let user_agent = entry.get("userAgent").and_then(|v| v.as_str()).map(|s| js_string_slice(s, 512));
    LogEntry {
        timestamp,
        level,
        origin: origin.to_string(),
        message,
        description,
        source,
        count,
        platform,
        client_id,
        user_agent,
    }
}

pub struct LogFilter {
    pub level: Option<String>,
    pub origin: Option<String>,
    pub since: Option<u64>,
    pub exclude_levels: Vec<String>,
    pub exclude_origins: Vec<String>,
    pub exclude_background: bool,
    pub before_id: Option<i64>,
    pub limit: Option<i64>,
}

fn build_filter_where(filter: &LogFilter, include_before_id: bool) -> (Vec<String>, Vec<rusqlite::types::Value>) {
    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(level) = &filter.level {
        conditions.push("level = ?".into());
        params.push(level.clone().into());
    }
    if let Some(origin) = &filter.origin {
        conditions.push("origin = ?".into());
        params.push(origin.clone().into());
    }
    if let Some(since) = filter.since {
        conditions.push("timestamp >= ?".into());
        params.push((since as i64).into());
    }
    if !filter.exclude_levels.is_empty() {
        let placeholders = vec!["?"; filter.exclude_levels.len()].join(",");
        conditions.push(format!("level NOT IN ({placeholders})"));
        params.extend(filter.exclude_levels.iter().map(|l| l.clone().into()));
    }
    if !filter.exclude_origins.is_empty() {
        let placeholders = vec!["?"; filter.exclude_origins.len()].join(",");
        conditions.push(format!("origin NOT IN ({placeholders})"));
        params.extend(filter.exclude_origins.iter().map(|l| l.clone().into()));
    }
    if filter.exclude_background {
        let placeholders = vec!["?"; BACKGROUND_SOURCES.len()].join(",");
        conditions.push(format!("(source IS NULL OR source NOT IN ({placeholders}))"));
        params.extend(BACKGROUND_SOURCES.iter().map(|s| s.to_string().into()));
    }
    if include_before_id {
        if let Some(before_id) = filter.before_id {
            conditions.push("id < ?".into());
            params.push(before_id.into());
        }
    }
    (conditions, params)
}

pub fn query_logs(store: &LogStore, filter: &LogFilter) -> Value {
    let (conditions, params) = build_filter_where(filter, true);
    let where_sql = if conditions.is_empty() { String::new() } else { format!("WHERE {}", conditions.join(" AND ")) };
    let lim = filter.limit.unwrap_or(500).clamp(1, 5000);
    let sql = format!("SELECT * FROM logs {where_sql} ORDER BY id DESC LIMIT ?");
    let inner = lock_inner(&store.inner);
    let mut stmt = match inner.conn.prepare(&sql) {
        Ok(stmt) => stmt,
        Err(_) => return json!([]),
    };
    let mut rows = match stmt.query(rusqlite::params_from_iter(params.iter().cloned().chain(std::iter::once(lim.into())))) {
        Ok(rows) => rows,
        Err(_) => return json!([]),
    };
    let mut out = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        out.push(json!({
            "id": row.get::<_, i64>(0).ok(),
            "timestamp": row.get::<_, i64>(1).ok(),
            "level": row.get::<_, String>(2).ok(),
            "origin": row.get::<_, String>(3).ok(),
            "message": row.get::<_, String>(4).ok(),
            "description": row.get::<_, Option<String>>(5).ok().flatten(),
            "source": row.get::<_, Option<String>>(6).ok().flatten(),
            "count": row.get::<_, i64>(7).ok(),
            "platform": row.get::<_, Option<String>>(8).ok().flatten(),
            "clientId": row.get::<_, Option<String>>(9).ok().flatten(),
            "userAgent": row.get::<_, Option<String>>(10).ok().flatten(),
        }));
    }
    json!(out)
}

pub fn count_logs(store: &LogStore, filter: &LogFilter) -> i64 {
    let (conditions, params) = build_filter_where(filter, false);
    let where_sql = if conditions.is_empty() { String::new() } else { format!("WHERE {}", conditions.join(" AND ")) };
    let inner = lock_inner(&store.inner);
    let sql = format!("SELECT COUNT(*) FROM logs {where_sql}");
    inner.conn.query_row(&sql, rusqlite::params_from_iter(params), |r| r.get(0)).unwrap_or(0)
}

pub fn server_platform_label() -> String {
    let os = std::env::var("POCKETRISU_PLATFORM").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "macOS".into()
        } else if cfg!(target_os = "linux") {
            "Linux".into()
        } else if cfg!(target_os = "windows") {
            "Windows".into()
        } else if cfg!(target_os = "android") {
            "Android".into()
        } else {
            "unknown".into()
        }
    });
    format!("Rust · {os}")
}

/// The server logger: persists + echoes masked output.
pub struct ServerLogger {
    store: Arc<LogStore>,
    platform: String,
}

impl ServerLogger {
    pub fn new(store: Arc<LogStore>) -> Self {
        Self { store, platform: server_platform_label() }
    }

    pub fn log(&self, level: &str, message: &str, description: Option<&str>) {
        let masked_message = mask_sensitive(message);
        let masked_description = description.map(mask_sensitive);
        self.store.add_log(LogEntry {
            timestamp: crate::state::now_ms(),
            level: level.into(),
            origin: "server".into(),
            message: masked_message.clone(),
            description: masked_description.clone(),
            source: Some("server".into()),
            count: 1,
            platform: Some(self.platform.clone()),
            client_id: None,
            user_agent: None,
        });
        println!("[{level}] {masked_message}");
        if let Some(description) = masked_description {
            println!("{description}");
        }
    }

    pub fn error(&self, message: &str) {
        self.log("error", message, None);
    }
    pub fn warning(&self, message: &str) {
        self.log("warning", message, None);
    }
    pub fn info(&self, message: &str) {
        self.log("info", message, None);
    }
}

pub fn use_duration() {
    let _ = Duration::from_secs(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_secrets() {
        let masked = mask_sensitive("key=sk-ant-api03-abcdefghijklmnopqrstuvwxyz and Bearer abcdef1234567890");
        assert!(masked.contains("[REDACTED_API_KEY]"), "{masked}");
        assert!(masked.contains("Bearer [REDACTED_TOKEN]"), "{masked}");
    }

    #[test]
    fn masks_query_param_secrets_and_goog_key() {
        // securityHardening.test.ts:271-288 parity.
        let url = mask_sensitive("https://api.example.com/v1?key=AIzaSecret123&token=tok_secret_456&safe=1");
        assert!(!url.contains("AIzaSecret123"), "{url}");
        assert!(!url.contains("tok_secret_456"), "{url}");
        assert!(url.contains("safe=1"), "{url}");
        let header = mask_sensitive("x-goog-api-key: AIzaGoogSecret999");
        assert!(!header.contains("AIzaGoogSecret999"), "{header}");
    }

    #[test]
    fn batch_and_query() {
        let dir = std::env::temp_dir().join(format!("prust-logs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = LogStore::open(&dir).unwrap();
        let entries = vec![
            json!({ "message": "hello", "level": "error" }),
            json!({ "message": "world", "level": "info", "origin": "server" }),
        ];
        assert_eq!(store.add_log_batch(&entries).unwrap(), 2);
        let filter = LogFilter { level: None, origin: Some("server".into()), since: None, exclude_levels: vec![], exclude_origins: vec![], exclude_background: false, before_id: None, limit: None };
        assert_eq!(count_logs(&store, &filter), 1);
        let rows = query_logs(&store, &filter);
        assert_eq!(rows[0]["message"], "world");
        let with_before = LogFilter { level: None, origin: None, since: None, exclude_levels: vec![], exclude_origins: vec![], exclude_background: false, before_id: Some(2), limit: None };
        assert_eq!(count_logs(&store, &with_before), 2);
        assert_eq!(query_logs(&store, &with_before).as_array().unwrap().len(), 1);
        store.clear().unwrap();
        assert_eq!(count_logs(&store, &filter), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_add_log_batch_and_clear_do_not_deadlock() {
        let dir = std::env::temp_dir().join(format!("prust-logs-conc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(LogStore::open(&dir).unwrap());
        let mut handles = Vec::new();
        for t in 0..4 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..120 {
                    let batch = vec![json!({ "message": format!("t{t}-{i}"), "level": "info" })];
                    let _ = store.add_log_batch(&batch);
                    if i % 35 == 0 {
                        let _ = store.clear();
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_rotates_existing_rows_above_max() {
        let dir = std::env::temp_dir().join(format!("prust-logs-open-rot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let conn = rusqlite::Connection::open(dir.join("logs.db")).unwrap();
            conn.execute(
                "CREATE TABLE logs (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp INTEGER NOT NULL, level TEXT NOT NULL, origin TEXT NOT NULL, message TEXT NOT NULL, description TEXT, source TEXT, count INTEGER NOT NULL DEFAULT 1, platform TEXT, client_id TEXT, user_agent TEXT)",
                [],
            ).unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            {
                let mut stmt = tx.prepare("INSERT INTO logs (timestamp, level, origin, message) VALUES (1, 'info', 'client', ?1)").unwrap();
                for i in 0..(MAX_ROWS + 50) {
                    stmt.execute(params![format!("m-{i}")]).unwrap();
                }
            }
            tx.commit().unwrap();
        }
        let store = LogStore::open(&dir).unwrap();
        let all = LogFilter { level: None, origin: None, since: None, exclude_levels: vec![], exclude_origins: vec![], exclude_background: false, before_id: None, limit: None };
        assert_eq!(count_logs(&store, &all), MAX_ROWS);
        let _ = std::fs::remove_dir_all(&dir);
    }
}