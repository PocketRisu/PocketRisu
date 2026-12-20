//! Request logs + token usage statistics (request-logs.cjs): own SQLite file
//! (save/request-logs.db), byte-budgeted rotation of bodies, never-rotated
//! usage rows.

use crate::logs::mask_sensitive;
use rusqlite::params;
use serde_json::{json, Value};
use std::sync::Mutex;

const MAX_TOTAL_BYTES: i64 = 256 * 1024 * 1024;
const MAX_PLUGIN_BYTES: i64 = 32 * 1024 * 1024;
const MIN_ROWS: i64 = 50;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BATCH_SIZE: usize = 50;
const ROTATE_EVERY_N_ROWS: i64 = 20;

const CATEGORIES: [&str; 6] = ["llm", "tts", "image", "translate", "embedding", "other"];
const ROUTES: [&str; 3] = ["direct", "proxy", "job"];
const SOURCES: [&str; 11] = [
    "main", "translate", "memory", "emotion", "sub", "preview", "test", "tts", "image", "plugin", "other",
];

pub struct RequestLogs {
    conn: Mutex<rusqlite::Connection>,
    inserted_since_rotate: Mutex<i64>,
}

fn truncate_body(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_string(), false);
    }
    let half = max_bytes / 2;
    let head_end = cut_at(value, half);
    let tail_start = value.len().saturating_sub(half);
    let tail_start = char_boundary(value, tail_start);
    let omitted = ((value.len() - max_bytes) / 1024).max(1);
    (format!("{}\n\n...[{omitted} KB omitted]...\n\n{}", &value[..head_end], &value[tail_start..]), true)
}

fn truncate_tail(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_string(), false);
    }
    let end = char_boundary(value, max_bytes);
    (format!("{}...[truncated]", &value[..end]), true)
}

fn cut_at(value: &str, target: usize) -> usize {
    char_boundary(value, target)
}

fn char_boundary(value: &str, target: usize) -> usize {
    let mut end = target.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn slice_chars(value: &str, max_chars: usize) -> String {
    if value.len() <= max_chars {
        return value.to_string();
    }
    match value.char_indices().nth(max_chars) {
        Some((idx, _)) => value[..idx].to_string(),
        None => value.to_string(),
    }
}

fn str_value(value: Option<&Value>, max: Option<usize>) -> Option<String> {
    let raw = value?;
    if raw.is_null() {
        return None;
    }
    let text = match raw {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if text.is_empty() && matches!(raw, Value::String(_)) && max.is_some() {
        return Some(text);
    }
    match max {
        Some(max) => Some(slice_chars(&text, max)),
        None => Some(text),
    }
}

/// `toNonNegInt` in request-logs.cjs: the usage table counts what the client did
/// not report as zero, and a negative count is a client bug, not a credit.
fn to_non_neg_int(value: Option<&Value>) -> i64 {
    to_int(value).filter(|n| *n >= 0).unwrap_or(0)
}

/// request-logs.cjs MAX_STAT_INT: a client-sent 1e20 must not overflow the
/// SQLite `SUM()` the usage dashboard runs.
const MAX_STAT_INT: f64 = 1_000_000_000_000.0;
/// ECMAScript max Date (`8.64e15` ms).
const MAX_DATE_MS: f64 = 8.64e15;

fn to_int(value: Option<&Value>) -> Option<i64> {
    value
        .and_then(|v| v.as_f64())
        .filter(|f| f.is_finite())
        .map(|f| f.round().clamp(-MAX_STAT_INT, MAX_STAT_INT) as i64)
}

fn day_key(timestamp: u64) -> String {
    crate::state::day_key_ms(timestamp)
}

pub struct NormalizedEntry {
    pub row: Vec<rusqlite::types::Value>,
    pub usage: Vec<rusqlite::types::Value>,
    /// Statistics are token-shaped: request-logs.cjs only admits `llm` rows
    /// into the never-rotated usage table ("TTS/image/polling traffic would
    /// permanently inflate the request count with rows that have no tokens").
    pub llm: bool,
}

/// JS truthiness: the client sends `success: 1` or `streaming: "true"` for these
/// flags, and `entry.success ? 1 : 0` counts both as set — reading them as
/// `as_bool()` logged a successful request as a failure.
fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn normalize_entry(entry: &Value) -> NormalizedEntry {
    // request-logs.cjs takes the entry's own finite number as-is, zero included,
    // and only falls back to the clock when the field is not a number.
    let timestamp = entry
        .get("timestamp")
        .and_then(|v| v.as_f64())
        .filter(|t| t.is_finite() && t.abs() <= MAX_DATE_MS)
        .map(|t| t as i64)
        .unwrap_or_else(|| crate::state::now_ms() as i64);
    let category = entry
        .get("category")
        .and_then(|v| v.as_str())
        .filter(|c| CATEGORIES.contains(c))
        .unwrap_or("other");
    let source = entry
        .get("source")
        .and_then(|v| v.as_str())
        .filter(|s| SOURCES.contains(s))
        .unwrap_or("other");
    let route = entry.get("route").and_then(|v| v.as_str()).filter(|r| ROUTES.contains(r));
    let headers = entry.get("requestHeaders").and_then(|v| v.as_str()).map(|h| {
        let h = mask_sensitive(&js_slice(h, MAX_HEADER_BYTES * 2));
        truncate_tail(&h, MAX_HEADER_BYTES)
    });
    let body = entry.get("requestBody").and_then(|v| v.as_str()).map(|b| {
        // request-logs.cjs keeps head + omitted marker + tail of the RAW body;
        // pre-slicing dropped the tail (the newest messages).
        let (text, truncated) = truncate_body(b, MAX_BODY_BYTES);
        let (masked, truncated2) = truncate_body(&mask_sensitive(&text), MAX_BODY_BYTES);
        (masked, truncated || truncated2)
    });
    let response = entry.get("responseBody").and_then(|v| v.as_str()).map(|r| {
        let r = mask_sensitive(&js_slice(r, MAX_BODY_BYTES * 2));
        truncate_tail(&r, MAX_BODY_BYTES)
    });
    let size_bytes = (headers.as_ref().map(|(t, _)| t.len()).unwrap_or(0)
        + body.as_ref().map(|(t, _)| t.len()).unwrap_or(0)
        + response.as_ref().map(|(t, _)| t.len()).unwrap_or(0)) as i64;
    // Masked first (several providers put the key in the query string), then cut
    // to the 2048 characters the column holds.
    let url: String = {
        let raw = str_value(entry.get("url"), Some(8192)).unwrap_or_default();
        str_value(Some(&Value::String(mask_sensitive(&raw))), Some(2048)).unwrap_or_default()
    };
    let error_message = entry.get("errorMessage").and_then(|v| v.as_str()).map(|e| {
        js_slice(&mask_sensitive(&js_slice(e, 8000)), 2000)
    });

    let row = vec![
        (timestamp).into(),
        category.to_string().into(),
        source.to_string().into(),
        str_value(entry.get("chatId"), Some(128)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        str_value(entry.get("generationId"), Some(128)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        str_value(entry.get("model"), Some(128)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        str_value(entry.get("provider"), Some(64)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        url.into(),
        str_value(entry.get("method"), Some(16)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        to_int(entry.get("status")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        (js_truthy(entry.get("success")) as i64).into(),
        (js_truthy(entry.get("aborted")) as i64).into(),
        route.map(|r| r.to_string().into()).unwrap_or(rusqlite::types::Value::Null),
        (js_truthy(entry.get("streaming")) as i64).into(),
        to_int(entry.get("durationMs")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        to_int(entry.get("firstTokenMs")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        to_int(entry.get("inputTokens")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        to_int(entry.get("outputTokens")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        to_int(entry.get("cachedTokens")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        to_int(entry.get("reasoningTokens")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        headers.as_ref().map(|(t, _)| t.clone().into()).unwrap_or(rusqlite::types::Value::Null),
        body.as_ref().map(|(t, _)| t.clone().into()).unwrap_or(rusqlite::types::Value::Null),
        response.as_ref().map(|(t, _)| t.clone().into()).unwrap_or(rusqlite::types::Value::Null),
        str_value(entry.get("responseType"), Some(32)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        error_message.map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        ((headers.as_ref().map(|(_, t)| *t).unwrap_or(false) || body.as_ref().map(|(_, t)| *t).unwrap_or(false) || response.as_ref().map(|(_, t)| *t).unwrap_or(false)) as i64).into(),
        size_bytes.into(),
        str_value(entry.get("clientId"), Some(64)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
    ];
    let usage = vec![
        (timestamp).into(),
        day_key(timestamp.max(0) as u64).into(),
        category.to_string().into(),
        source.to_string().into(),
        str_value(entry.get("model"), Some(128)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        str_value(entry.get("provider"), Some(64)).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        (js_truthy(entry.get("success")) as i64).into(),
        (js_truthy(entry.get("streaming")) as i64).into(),
        to_int(entry.get("durationMs")).map(Into::into).unwrap_or(rusqlite::types::Value::Null),
        to_non_neg_int(entry.get("inputTokens")).into(),
        to_non_neg_int(entry.get("outputTokens")).into(),
        to_non_neg_int(entry.get("cachedTokens")).into(),
        to_non_neg_int(entry.get("reasoningTokens")).into(),
    ];
    NormalizedEntry { row, usage, llm: category == "llm" }
}

fn js_slice(value: &str, max_chars: usize) -> String {
    slice_chars(value, max_chars)
}

impl RequestLogs {
    pub fn open(save_dir: &std::path::Path) -> rusqlite::Result<Self> {
        let _ = std::fs::create_dir_all(save_dir);
        let mut conn = rusqlite::Connection::open(save_dir.join("request-logs.db"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA journal_size_limit = 67108864;
             PRAGMA auto_vacuum = INCREMENTAL;",
        )?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                category TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'other',
                chat_id TEXT, generation_id TEXT, model TEXT, provider TEXT,
                url TEXT NOT NULL, method TEXT, status INTEGER,
                success INTEGER NOT NULL,
                aborted INTEGER NOT NULL DEFAULT 0,
                route TEXT,
                streaming INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER, first_token_ms INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, cached_tokens INTEGER, reasoning_tokens INTEGER,
                request_headers TEXT, request_body TEXT, response_body TEXT,
                response_type TEXT, error_message TEXT,
                truncated INTEGER NOT NULL DEFAULT 0,
                size_bytes INTEGER NOT NULL DEFAULT 0,
                client_id TEXT
            )",
            [],
        )?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_requests_timestamp ON requests(timestamp DESC)", [])?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_requests_chat ON requests(chat_id)", [])?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_requests_category ON requests(category)", [])?;
        crate::db::ensure_private_sqlite_files(&save_dir.join("request-logs.db"));
        conn.execute(
            "CREATE TABLE IF NOT EXISTS usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp INTEGER NOT NULL,
                day TEXT NOT NULL,
                category TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'other',
                model TEXT, provider TEXT,
                success INTEGER NOT NULL,
                streaming INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cached_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_usage_day ON usage(day)", [])?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_usage_timestamp ON usage(timestamp DESC)", [])?;
        conn.execute("CREATE INDEX IF NOT EXISTS idx_usage_model ON usage(model)", [])?;
        // request-logs.cjs 649-662: idempotent startup re-masking of cleartext query credentials.
        if let Ok(leaky) = (|| -> rusqlite::Result<Vec<(i64, String)>> {
            let mut stmt = conn.prepare("SELECT id, url FROM requests WHERE url LIKE '%key=%' OR url LIKE '%token=%'")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            rows.collect()
        })() {
            if !leaky.is_empty() {
                if let Ok(tx) = conn.transaction() {
                    if let Ok(mut fix) = tx.prepare("UPDATE requests SET url = ? WHERE id = ?") {
                        for (id, url) in leaky {
                            let masked = mask_sensitive(&url);
                            if masked != url {
                                let _ = fix.execute(params![masked, id]);
                            }
                        }
                    }
                    let _ = tx.commit();
                }
            }
        }
        let store = Self { conn: Mutex::new(conn), inserted_since_rotate: Mutex::new(0) };
        store.rotate_now();
        Ok(store)
    }

    pub fn checkpoint_wal(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
    }

    pub fn add_batch(&self, entries: &[Value]) -> rusqlite::Result<usize> {
        let capped = if entries.len() > MAX_BATCH_SIZE {
            &entries[entries.len() - MAX_BATCH_SIZE..]
        } else {
            entries
        };
        // An entry without a URL is not a request: request-logs.cjs drops it
        // rather than storing a row the usage charts would have to explain.
        let prepared: Vec<NormalizedEntry> = capped
            .iter()
            .filter(|entry| entry.is_object() && entry.get("url").and_then(|v| v.as_str()).is_some())
            .map(normalize_entry)
            .collect();
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        for entry in &prepared {
            tx.prepare_cached(
                "INSERT INTO requests (
                    timestamp, category, source, chat_id, generation_id, model, provider,
                    url, method, status, success, aborted, route, streaming,
                    duration_ms, first_token_ms,
                    input_tokens, output_tokens, cached_tokens, reasoning_tokens,
                    request_headers, request_body, response_body, response_type,
                    error_message, truncated, size_bytes, client_id
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28)",
            )?
            .execute(rusqlite::params_from_iter(entry.row.iter().cloned()))?;
            if !entry.llm {
                continue;
            }
            tx.prepare_cached(
                "INSERT INTO usage (
                    timestamp, day, category, source, model, provider, success, streaming, duration_ms,
                    input_tokens, output_tokens, cached_tokens, reasoning_tokens
                ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            )?
            .execute(rusqlite::params_from_iter(entry.usage.iter().cloned()))?;
        }
        tx.commit()?;
        let n = prepared.len();
        drop(conn);
        let should_rotate = {
            let mut since = self.inserted_since_rotate.lock().unwrap_or_else(|e| e.into_inner());
            *since += n as i64;
            *since >= ROTATE_EVERY_N_ROWS
        };
        if should_rotate {
            self.rotate_now();
        }
        Ok(n)
    }

    fn rotate_now(&self) {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let deleted_plugin = conn
            .execute(
                "DELETE FROM requests WHERE id IN (
                    SELECT id FROM (
                        SELECT id, SUM(size_bytes) OVER (ORDER BY id DESC) AS running
                        FROM requests WHERE source = 'plugin'
                    ) WHERE running > ?1
                )",
                params![MAX_PLUGIN_BYTES],
            )
            .unwrap_or(0);
        let deleted_total = conn
            .execute(
                "DELETE FROM requests WHERE id IN (
                    SELECT id FROM (
                        SELECT id,
                               SUM(size_bytes) OVER (ORDER BY id DESC) AS running,
                               ROW_NUMBER() OVER (ORDER BY id DESC) AS rn
                        FROM requests
                    )
                    WHERE running > ?1 AND rn > ?2
                )",
                params![MAX_TOTAL_BYTES, MIN_ROWS],
            )
            .unwrap_or(0);
        if deleted_plugin > 0 || deleted_total > 0 {
            let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
        }
        *self.inserted_since_rotate.lock().unwrap_or_else(|e| e.into_inner()) = 0;
    }

    /// URL query params arrive as strings (httpx::query_json) while unit tests
    /// pass camelCase JSON; accept both spellings and string-encoded numbers,
    /// like request-logs.cjs parseNum/parseCsv over express's query object.
    fn param_str<'a>(query: &'a Value, names: &[&'a str]) -> Option<&'a str> {
        names.iter().find_map(|name| query.get(*name)).and_then(|v| v.as_str())
    }

    fn param_num(query: &Value, names: &[&str]) -> Option<i64> {
        let value = names.iter().find_map(|name| query.get(*name))?;
        let number = match value {
            Value::Number(_) => value.as_f64(),
            Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok(),
            _ => None,
        }?;
        // express hands the route `Number(v)`; a NaN bound never matches a row.
        if number.is_finite() {
            Some(number as i64)
        } else {
            None
        }
    }

    fn param_flag(query: &Value, bool_name: &str, url_name: &str) -> bool {
        query.get(bool_name).and_then(|v| v.as_bool()) == Some(true)
            || matches!(
                query.get(url_name),
                Some(Value::String(s)) if s == "1"
            )
            || query.get(url_name).and_then(|v| v.as_bool()) == Some(true)
    }

    fn request_where(query: &Value, include_before_id: bool) -> (String, Vec<rusqlite::types::Value>) {
        let mut conditions = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(categories) = Self::param_str(query, &["categories"]).map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>()) {
            if !categories.is_empty() {
                let placeholders = vec!["?"; categories.len()].join(",");
                conditions.push(format!("category IN ({placeholders})"));
                params.extend(categories.into_iter().map(Into::into));
            }
        }
        if let Some(sources) = Self::param_str(query, &["sources"]).map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>()) {
            if !sources.is_empty() {
                let placeholders = vec!["?"; sources.len()].join(",");
                conditions.push(format!("source IN ({placeholders})"));
                params.extend(sources.into_iter().map(Into::into));
            }
        }
        if let Some(chat_id) = Self::param_str(query, &["chat_id", "chatId"]) {
            conditions.push("chat_id = ?".into());
            params.push(chat_id.to_string().into());
        }
        if Self::param_flag(query, "successOnly", "success") {
            conditions.push("success = 1".into());
        }
        if Self::param_flag(query, "failedOnly", "failed") {
            conditions.push("success = 0".into());
        }
        if let Some(since) = Self::param_num(query, &["since"]) {
            conditions.push("timestamp >= ?".into());
            params.push(since.into());
        }
        if let Some(until) = Self::param_num(query, &["until"]) {
            conditions.push("timestamp <= ?".into());
            params.push(until.into());
        }
        if include_before_id {
            if let Some(before_id) = Self::param_num(query, &["before_id", "beforeId"]) {
                conditions.push("id < ?".into());
                params.push(before_id.into());
            }
        }
        let where_sql = if conditions.is_empty() { String::new() } else { format!("WHERE {}", conditions.join(" AND ")) };
        (where_sql, params)
    }

    pub fn query(&self, query: &Value, with_bodies: bool) -> Value {
        let (where_sql, params) = Self::request_where(query, true);
        // request-logs.cjs: Math.min(Math.max(Number(limit) || 50, 1), 500).
        let limit = Self::param_num(query, &["limit"])
            .filter(|n| *n != 0)
            .unwrap_or(50)
            .clamp(1, 500);
        let sql = if with_bodies {
            format!("SELECT * FROM requests {where_sql} ORDER BY id DESC LIMIT ?")
        } else {
            format!(
                "SELECT id, timestamp, category, source, chat_id, generation_id, model, provider, url, method,
                        status, success, aborted, route, streaming, duration_ms, first_token_ms,
                        input_tokens, output_tokens, cached_tokens, reasoning_tokens,
                        response_type, error_message, truncated, size_bytes, client_id
                 FROM requests {where_sql} ORDER BY id DESC LIMIT ?"
            )
        };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = match conn.prepare(&sql) {
            Ok(stmt) => stmt,
            Err(_) => return json!([]),
        };
        let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(params.into_iter().chain(std::iter::once(limit.into())))) else {
            return json!([]);
        };
        let mut out = Vec::new();
        while let Ok(Some(row)) = rows.next() {
            out.push(row_to_value(row, with_bodies));
        }
        json!(out)
    }

    pub fn count(&self, query: &Value) -> i64 {
        let (where_sql, params) = Self::request_where(query, false);
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            &format!("SELECT COUNT(*) FROM requests {where_sql}"),
            rusqlite::params_from_iter(params),
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn get(&self, id: i64) -> Option<Value> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare("SELECT * FROM requests WHERE id = ?").ok()?;
        let mut rows = stmt.query(params![id]).ok()?;
        rows.next().ok().and_then(|r| r).map(|row| row_to_value(row, true))
    }

    pub fn clear(&self) -> rusqlite::Result<()> {
        // request-logs.cjs clearRequestLogs: the statistics outlive the bodies,
        // so this never touches the usage table — DELETE /api/request-logs
        // clears usage only with ?usage=1 (clear_usage).
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM requests", [])?;
        *self.inserted_since_rotate.lock().unwrap_or_else(|e| e.into_inner()) = 0;
        // Without this the file keeps its old size and "clear all" reclaims
        // nothing the user can see in the storage gauge (reclaimFreePages).
        let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
        Ok(())
    }

    pub fn clear_bodies(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM requests", [])?;
        Ok(())
    }

    pub fn clear_usage(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM usage", [])?;
        let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
        Ok(())
    }

    fn usage_where(query: &Value) -> (String, Vec<rusqlite::types::Value>) {
        let mut conditions = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(categories) = Self::param_str(query, &["categories"]).map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>()) {
            if !categories.is_empty() {
                let placeholders = vec!["?"; categories.len()].join(",");
                conditions.push(format!("category IN ({placeholders})"));
                params.extend(categories.into_iter().map(Into::into));
            }
        }
        if let Some(sources) = Self::param_str(query, &["sources"]).map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>()) {
            if !sources.is_empty() {
                let placeholders = vec!["?"; sources.len()].join(",");
                conditions.push(format!("source IN ({placeholders})"));
                params.extend(sources.into_iter().map(Into::into));
            }
        }
        if let Some(models) = Self::param_str(query, &["models"]).map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>()) {
            if !models.is_empty() {
                let placeholders = vec!["?"; models.len()].join(",");
                conditions.push(format!("model IN ({placeholders})"));
                params.extend(models.into_iter().map(Into::into));
            }
        }
        if let Some(since) = Self::param_num(query, &["since"]) {
            conditions.push("timestamp >= ?".into());
            params.push(since.into());
        }
        if let Some(until) = Self::param_num(query, &["until"]) {
            conditions.push("timestamp <= ?".into());
            params.push(until.into());
        }
        if Self::param_flag(query, "successOnly", "success") {
            conditions.push("success = 1".into());
        }
        let where_sql = if conditions.is_empty() { String::new() } else { format!("WHERE {}", conditions.join(" AND ")) };
        (where_sql, params)
    }

    pub fn usage(&self, query: &Value) -> Value {
        let (where_sql, params) = Self::usage_where(query);
        // Same column order as request-logs.cjs SUMS (requests, failed,
        // tokens, avg duration) — the field names the client reads are the
        // camelCase keys zero_fill() produces there.
        const SUMS: &str = "COUNT(*), SUM(CASE WHEN success = 0 THEN 1 ELSE 0 END), SUM(input_tokens), SUM(output_tokens), SUM(cached_tokens), SUM(reasoning_tokens), AVG(duration_ms)";
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let zero_fill = || json!({
            "requests": 0, "failed": 0, "inputTokens": 0, "outputTokens": 0,
            "cachedTokens": 0, "reasoningTokens": 0, "avgDurationMs": Value::Null,
        });
        let read_sums = |r: &rusqlite::Row, offset: usize| -> rusqlite::Result<Value> {
            Ok(json!({
                "requests": r.get::<_, i64>(offset)?,
                "failed": r.get::<_, Option<i64>>(offset + 1)?.unwrap_or(0),
                "inputTokens": r.get::<_, Option<i64>>(offset + 2)?.unwrap_or(0),
                "outputTokens": r.get::<_, Option<i64>>(offset + 3)?.unwrap_or(0),
                "cachedTokens": r.get::<_, Option<i64>>(offset + 4)?.unwrap_or(0),
                "reasoningTokens": r.get::<_, Option<i64>>(offset + 5)?.unwrap_or(0),
                "avgDurationMs": r.get::<_, Option<f64>>(offset + 6)?.map(|f| f.round() as i64),
            }))
        };
        let total = conn
            .query_row(
                &format!("SELECT {SUMS} FROM usage {where_sql}"),
                rusqlite::params_from_iter(params.clone()),
                |r| read_sums(r, 0),
            )
            .unwrap_or_else(|_| zero_fill());
        let grouped = |sql: String, keys: &[&str]| -> Vec<Value> {
            conn.prepare(&sql)
                .and_then(|mut stmt| {
                    let rows = stmt.query_map(rusqlite::params_from_iter(params.clone()), |r| {
                        let mut map = serde_json::Map::new();
                        for (i, name) in keys.iter().enumerate() {
                            // model/provider can be NULL; day/source are not but
                            // Option<String> handles both and matches the Node
                            // row-to-json shape (null becomes JSON null).
                            let value = r.get::<_, Option<String>>(i)?;
                            map.insert((*name).to_string(), value.map(Value::String).unwrap_or(Value::Null));
                        }
                        let sums = read_sums(r, keys.len())?;
                        map.extend(sums.as_object().cloned().unwrap_or_default());
                        Ok(Value::Object(map))
                    })?;
                    Ok(rows.filter_map(|r| r.ok()).collect::<Vec<Value>>())
                })
                .unwrap_or_default()
        };
        let daily = grouped(
            format!("SELECT day, {SUMS} FROM usage {where_sql} GROUP BY day ORDER BY day ASC"),
            &["day"],
        );
        let by_model = grouped(
            format!("SELECT model, provider, {SUMS} FROM usage {where_sql} GROUP BY model, provider ORDER BY (SUM(input_tokens) + SUM(output_tokens)) DESC"),
            &["model", "provider"],
        );
        let by_source = grouped(
            format!("SELECT source, {SUMS} FROM usage {where_sql} GROUP BY source ORDER BY (SUM(input_tokens) + SUM(output_tokens)) DESC"),
            &["source"],
        );
        json!({
            "total": total,
            "daily": daily,
            "byModel": by_model,
            "bySource": by_source,
        })
    }

    pub fn storage_stats(&self) -> Value {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let (request_count, request_bytes) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM requests",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap_or((0, 0));
        let usage_count = conn
            .query_row("SELECT COUNT(*) FROM usage", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0);
        json!({
            "requestCount": request_count,
            "requestBytes": request_bytes,
            "usageCount": usage_count,
            "maxTotalBytes": MAX_TOTAL_BYTES,
            "maxPluginBytes": MAX_PLUGIN_BYTES,
        })
    }

    /// Distinct values present in the usage table (request-logs.cjs
    /// usageDimensions) — drives the filter chips without the client having
    /// to page through every row first.
    pub fn usage_dimensions(&self) -> Value {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let distinct = |sql: &str| -> Vec<String> {
            conn.prepare(sql)
                .and_then(|mut stmt| Ok(stmt.query_map([], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok()).collect()))
                .unwrap_or_default()
        };
        json!({
            "models": distinct("SELECT DISTINCT model FROM usage WHERE model IS NOT NULL ORDER BY model"),
            "categories": distinct("SELECT DISTINCT category FROM usage ORDER BY category"),
            "sources": distinct("SELECT DISTINCT source FROM usage ORDER BY source"),
        })
    }
}

fn row_to_value(row: &rusqlite::Row, with_bodies: bool) -> Value {
    if with_bodies {
        json!({
            "id": row.get::<_, i64>(0).ok(),
            "timestamp": row.get::<_, i64>(1).ok(),
            "category": row.get::<_, String>(2).ok(),
            "source": row.get::<_, String>(3).ok(),
            "chatId": row.get::<_, Option<String>>(4).ok().flatten(),
            "generationId": row.get::<_, Option<String>>(5).ok().flatten(),
            "model": row.get::<_, Option<String>>(6).ok().flatten(),
            "provider": row.get::<_, Option<String>>(7).ok().flatten(),
            "url": row.get::<_, String>(8).ok(),
            "method": row.get::<_, Option<String>>(9).ok().flatten(),
            "status": row.get::<_, Option<i64>>(10).ok().flatten(),
            "success": row.get::<_, i64>(11).ok().unwrap_or(0) == 1,
            "aborted": row.get::<_, i64>(12).ok().unwrap_or(0) == 1,
            "route": row.get::<_, Option<String>>(13).ok().flatten(),
            "streaming": row.get::<_, i64>(14).ok().unwrap_or(0) == 1,
            "durationMs": row.get::<_, Option<i64>>(15).ok().flatten(),
            "firstTokenMs": row.get::<_, Option<i64>>(16).ok().flatten(),
            "inputTokens": row.get::<_, Option<i64>>(17).ok().flatten(),
            "outputTokens": row.get::<_, Option<i64>>(18).ok().flatten(),
            "cachedTokens": row.get::<_, Option<i64>>(19).ok().flatten(),
            "reasoningTokens": row.get::<_, Option<i64>>(20).ok().flatten(),
            "requestHeaders": row.get::<_, Option<String>>("request_headers").ok().flatten(),
            "requestBody": row.get::<_, Option<String>>("request_body").ok().flatten(),
            "responseBody": row.get::<_, Option<String>>("response_body").ok().flatten(),
            "responseType": row.get::<_, Option<String>>("response_type").ok().flatten(),
            "errorMessage": row.get::<_, Option<String>>("error_message").ok().flatten(),
            "truncated": row.get::<_, i64>("truncated").ok().unwrap_or(0) == 1,
            "sizeBytes": row.get::<_, i64>("size_bytes").ok().unwrap_or(0),
            "clientId": row.get::<_, Option<String>>(28).ok().flatten(),
        })
    } else {
        json!({
            "id": row.get::<_, i64>(0).ok(),
            "timestamp": row.get::<_, i64>(1).ok(),
            "category": row.get::<_, String>(2).ok(),
            "source": row.get::<_, String>(3).ok(),
            "chatId": row.get::<_, Option<String>>(4).ok().flatten(),
            "generationId": row.get::<_, Option<String>>(5).ok().flatten(),
            "model": row.get::<_, Option<String>>(6).ok().flatten(),
            "provider": row.get::<_, Option<String>>(7).ok().flatten(),
            "url": row.get::<_, String>(8).ok(),
            "method": row.get::<_, Option<String>>(9).ok().flatten(),
            "status": row.get::<_, Option<i64>>(10).ok().flatten(),
            "success": row.get::<_, i64>(11).ok().unwrap_or(0) == 1,
            "aborted": row.get::<_, i64>(12).ok().unwrap_or(0) == 1,
            "route": row.get::<_, Option<String>>(13).ok().flatten(),
            "streaming": row.get::<_, i64>(14).ok().unwrap_or(0) == 1,
            "durationMs": row.get::<_, Option<i64>>(15).ok().flatten(),
            "firstTokenMs": row.get::<_, Option<i64>>(16).ok().flatten(),
            "inputTokens": row.get::<_, Option<i64>>(17).ok().flatten(),
            "outputTokens": row.get::<_, Option<i64>>(18).ok().flatten(),
            "cachedTokens": row.get::<_, Option<i64>>(19).ok().flatten(),
            "reasoningTokens": row.get::<_, Option<i64>>(20).ok().flatten(),
            "responseType": row.get::<_, Option<String>>(21).ok().flatten(),
            "errorMessage": row.get::<_, Option<String>>(22).ok().flatten(),
            "truncated": row.get::<_, i64>(23).ok().unwrap_or(0) == 1,
            "sizeBytes": row.get::<_, i64>(24).ok().unwrap_or(0),
            "clientId": row.get::<_, Option<String>>(25).ok().flatten(),
        })
    }
}

pub fn use_params() {
    let _ = params![1i64];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_query_rotate() {
        let dir = std::env::temp_dir().join(format!("prust-reqlogs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let logs = RequestLogs::open(&dir).unwrap();
        let entries = vec![json!({
            "timestamp": 1000,
            "category": "llm",
            "source": "main",
            "chatId": "c1",
            "model": "gpt",
            "url": "https://x?key=sk-abcdefghij0123456789",
            "success": true,
            "inputTokens": 10,
            "outputTokens": 20,
            "durationMs": 300,
            "requestBody": "{\"a\":1}",
            "responseBody": "hello",
        })];
        assert_eq!(logs.add_batch(&entries).unwrap(), 1);
        let rows = logs.query(&json!({}), false);
        assert_eq!(rows[0]["url"], "https://x?key=[REDACTED_API_KEY]");
        assert!(rows[0].get("requestBody").is_none());
        let full = logs.get(rows[0]["id"].as_i64().unwrap()).unwrap();
        assert_eq!(full["responseBody"], "hello");
        let usage = logs.usage(&json!({}));
        assert_eq!(usage["total"]["inputTokens"], 10);
        // request-logs.cjs queryUsage answers with `daily` (ascending, no
        // 365-day cut), not `byDay`.
        assert!(usage.get("byDay").is_none(), "{usage}");
        assert_eq!(usage["daily"].as_array().unwrap().len(), 1);
        assert_eq!(usage["byModel"][0]["requests"], 1);
        // byModel groups (model, provider) and always carries the provider key.
        assert!(usage["byModel"][0].get("provider").is_some(), "{}", usage["byModel"][0]);
        assert_eq!(usage["bySource"][0]["source"], "main");
    }

    /// The storage gauge reads these flat keys; the old nested shape rendered
    /// "NaN GB / NaN GB" in the live UI.
    #[test]
    fn storage_stats_matches_the_node_flat_shape() {
        let dir = std::env::temp_dir().join(format!("prust-reqlogs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let logs = RequestLogs::open(&dir).unwrap();
        let empty = logs.storage_stats();
        assert_eq!(empty["requestCount"], 0);
        assert_eq!(empty["requestBytes"], 0);
        assert_eq!(empty["usageCount"], 0);
        assert_eq!(empty["maxTotalBytes"], json!(MAX_TOTAL_BYTES));
        assert_eq!(empty["maxPluginBytes"], json!(MAX_PLUGIN_BYTES));
        logs.add_batch(&[json!({ "url": "https://x.test/a", "category": "llm", "success": true, "requestBody": "x", "responseBody": "y" })])
            .unwrap();
        let stats = logs.storage_stats();
        assert_eq!(stats["requestCount"], 1);
        assert!(stats["requestBytes"].as_i64().unwrap() > 0);
        assert_eq!(stats["usageCount"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// usage_dimensions is a DISTINCT scan of the usage table (request-logs.cjs
    /// usageDimensions), not a static vocabulary list.
    #[test]
    fn usage_dimensions_come_from_the_usage_table() {
        let dir = std::env::temp_dir().join(format!("prust-reqlogs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let logs = RequestLogs::open(&dir).unwrap();
        let blank = logs.usage_dimensions();
        assert_eq!(blank["models"], json!([]));
        assert_eq!(blank["categories"], json!([]));
        assert_eq!(blank["sources"], json!([]));
        logs.add_batch(&[
            json!({ "url": "https://x.test/a", "category": "llm", "source": "main", "model": "zeta", "provider": "p1" }),
            json!({ "url": "https://x.test/b", "category": "llm", "model": "alpha" }),
            // TTS traffic never reaches the usage table (request-logs.cjs).
            json!({ "url": "https://x.test/c", "category": "tts", "source": "other", "model": "vox" }),
        ])
            .unwrap();
        let dims = logs.usage_dimensions();
        assert_eq!(dims["models"], json!(["alpha", "zeta"]));
        assert_eq!(dims["categories"], json!(["llm"]));
        assert_eq!(dims["sources"], json!(["main", "other"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// routes.rs hands httpx::query_json output (every URL param a string,
    /// snake_case names) while the JSON tests use camelCase — both must bind.
    #[test]
    fn query_params_accept_url_strings_and_camel_case_json() {
        let dir = std::env::temp_dir().join(format!("prust-reqlogs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let logs = RequestLogs::open(&dir).unwrap();
        logs.add_batch(&[
            json!({ "timestamp": 1000, "url": "https://x.test/a", "category": "llm", "chatId": "c1", "success": true }),
            json!({ "timestamp": 2000, "url": "https://x.test/b", "category": "tts", "chatId": "c2", "success": false }),
        ])
            .unwrap();
        // URL form: chat_id / success=1 / failed=1 / before_id / since / until / limit as strings.
        assert_eq!(logs.query(&json!({ "chat_id": "c1" }), false).as_array().unwrap().len(), 1);
        assert_eq!(logs.query(&json!({ "success": "1" }), false).as_array().unwrap().len(), 1);
        assert_eq!(logs.query(&json!({ "failed": "1" }), false).as_array().unwrap().len(), 1);
        assert_eq!(logs.query(&json!({ "since": "2000", "until": "2000" }), false).as_array().unwrap().len(), 1);
        assert_eq!(logs.query(&json!({ "before_id": "2" }), false).as_array().unwrap().len(), 1);
        assert_eq!(logs.query(&json!({ "limit": "1" }), false).as_array().unwrap().len(), 1);
        // JSON form: camelCase with real numbers/bools.
        assert_eq!(logs.query(&json!({ "chatId": "c2", "successOnly": false, "failedOnly": true }), false).as_array().unwrap().len(), 1);
        assert_eq!(logs.query(&json!({ "beforeId": 2, "since": 1000, "until": 1000 }), false).as_array().unwrap().len(), 1);
        assert_eq!(logs.count(&json!({ "success": "1" })), 1);
        // Pagination cursor before_id must not reduce count().
        assert_eq!(logs.count(&json!({ "before_id": "2" })), 2);
        // Empty CSV filters must not emit invalid IN ().
        assert_eq!(logs.count(&json!({ "categories": "", "sources": ",,," })), 2);
        // usage_where binds the same vocabularies (categories/sources/models CSV).
        let usage = logs.usage(&json!({ "categories": "llm", "success": "1", "since": "1", "until": "99999999999" }));
        assert_eq!(usage["total"]["requests"], 1);
        assert_eq!(usage["total"]["failed"], 0);
        // Garbage numbers bind nothing instead of poisoning the WHERE list.
        assert_eq!(logs.query(&json!({ "since": "garbage" }), false).as_array().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// clearRequestLogs keeps the statistics: bodies die, usage rows survive
    /// until clear_usage (DELETE /api/request-logs?usage=1).
    #[test]
    fn clear_keeps_usage_until_clear_usage() {
        let dir = std::env::temp_dir().join(format!("prust-reqlogs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let logs = RequestLogs::open(&dir).unwrap();
        logs.add_batch(&[json!({ "url": "https://x.test/a", "category": "llm", "inputTokens": 5 })])
            .unwrap();
        logs.clear().unwrap();
        assert_eq!(logs.query(&json!({}), false).as_array().unwrap().len(), 0);
        assert_eq!(logs.usage(&json!({}))["total"]["requests"], 1);
        logs.clear_usage().unwrap();
        assert_eq!(logs.usage(&json!({}))["total"]["requests"], 0);
        // A cleared store still zero-fills every sums field (no missing keys).
        let usage = logs.usage(&json!({ "categories": "llm" }));
        assert_eq!(usage["total"]["avgDurationMs"], Value::Null);
        assert_eq!(usage["total"]["requests"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How the columns behave for values the client did not send as booleans or
    /// numbers, matching request-logs.cjs' JS coercions.
    #[test]
    fn flags_and_absent_counts_follow_the_node_coercions() {
        let dir = std::env::temp_dir().join(format!("prust-reqlogs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let logs = RequestLogs::open(&dir).unwrap();
        logs.add_batch(&[json!({
            "timestamp": 0,
            "category": "llm",
            "source": "main",
            "success": 1,
            "streaming": "true",
            "aborted": "",
            "url": format!("https://example.test/{}", "q".repeat(5000)),
        })])
            .unwrap();
        let rows = logs.query(&json!({}), false);
        let full = logs.get(rows[0]["id"].as_i64().unwrap()).unwrap();
        // A number or a non-empty string is truthy in JS; "" is not.
        assert_eq!(full["success"], true);
        assert_eq!(full["streaming"], true);
        assert_eq!(full["aborted"], false);
        // The entry's own timestamp is kept, zero included.
        assert_eq!(full["timestamp"], 0);
        assert_eq!(full["url"].as_str().unwrap().chars().count(), 2048);
        // Tokens nobody counted stay NULL in the request row, and the entry
        // without a url is not stored at all.
        assert!(full["inputTokens"].is_null(), "{full}");
        assert_eq!(logs.add_batch(&[json!({ "category": "llm" }), Value::Null]).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncates_bodies() {
        let big = "x".repeat(5 * 1024 * 1024);
        let (text, truncated) = truncate_body(&big, MAX_BODY_BYTES);
        assert!(truncated);
        assert!(text.len() < MAX_BODY_BYTES + 100);
        assert!(text.contains("omitted"));
    }

    #[test]
    fn handles_huge_timestamp_null_dimensions_and_startup_url_remasking() {
        let dir = std::env::temp_dir().join(format!("prust-reqlogs-w1-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("request-logs.db");
        {
            let logs = RequestLogs::open(&dir).unwrap();
            logs.add_batch(&[json!({
                "timestamp": 1e18,
                "category": "llm",
                "source": "main",
                "model": Value::Null,
                "provider": Value::Null,
                "url": "https://example.test/v1",
                "inputTokens": 3
            })])
            .unwrap();
            let dims = logs.usage_dimensions();
            assert_eq!(dims["models"], json!([]), "null model must stay SQL NULL, not literal \"null\": {dims}");
        }
        // Seed a legacy cleartext URL key row and reopen to test startup migration.
        // Assemble the synthetic Google API key fixture at runtime from short
        // chunks so static secret scanners do not flag a contiguous key literal.
        let fake_google_key = [
            "AI",
            "za",
            "Sy",
            "TestFixture",
            "_0123456789",
            "-abcdefghij",
        ]
        .concat();
        assert_eq!(fake_google_key.len(), 39);
        assert_eq!(mask_sensitive(&fake_google_key), "[REDACTED_API_KEY]");
        let legacy_url = format!("https://generativelanguage.googleapis.com/v1?key={fake_google_key}");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO requests (timestamp, category, source, url, success) VALUES (1000, 'llm', 'main', ?1, 1)",
                params![legacy_url],
            )
            .unwrap();
        }
        let reopened = RequestLogs::open(&dir).unwrap();
        let rows = reopened.query(&json!({}), false);
        let leaked = rows.as_array().unwrap().iter().any(|r| {
            r["url"]
                .as_str()
                .unwrap_or("")
                .contains(&fake_google_key[..18])
        });
        assert!(!leaked, "startup URL re-masking failed: {rows}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn day_key_matches_state_local_date_format() {
        let ts = 1_766_145_000_000u64;
        let key = day_key(ts);
        assert_eq!(key, crate::state::day_key_ms(ts));
        let re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap();
        assert!(re.is_match(&key), "unexpected request_logs day_key format: {key}");
    }
}