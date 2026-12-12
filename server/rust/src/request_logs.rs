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

fn str_value(value: Option<&Value>, max: Option<usize>) -> Option<String> {
    let raw = value?;
    let text = match raw {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if text.is_empty() && matches!(raw, Value::String(_)) && max.is_some() {
        return Some(text);
    }
    match max {
        Some(max) => {
            let chars: Vec<char> = text.chars().collect();
            if chars.len() > max {
                Some(chars[..max].iter().collect())
            } else {
                Some(text)
            }
        }
        None => Some(text),
    }
}

/// `toNonNegInt` in request-logs.cjs: the usage table counts what the client did
/// not report as zero, and a negative count is a client bug, not a credit.
fn to_non_neg_int(value: Option<&Value>) -> i64 {
    to_int(value).filter(|n| *n >= 0).unwrap_or(0)
}

fn to_int(value: Option<&Value>) -> Option<i64> {
    value.and_then(|v| v.as_f64()).map(|f| f.round() as i64)
}

fn day_key(timestamp: u64) -> String {
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_millis(timestamp);
    let local = chrono::DateTime::<chrono::Local>::from(when);
    local.format("%Y-%m-%d").to_string()
}

pub struct NormalizedEntry {
    pub row: Vec<rusqlite::types::Value>,
    pub usage: Vec<rusqlite::types::Value>,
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
        .filter(|t| t.is_finite())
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
        let b = js_slice(b, MAX_BODY_BYTES * 2);
        let (text, truncated) = truncate_body(&b, MAX_BODY_BYTES);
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
        day_key(timestamp as u64).into(),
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
    NormalizedEntry { row, usage }
}

fn js_slice(value: &str, max_chars: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= max_chars {
        value.to_string()
    } else {
        chars[..max_chars].iter().collect()
    }
}

impl RequestLogs {
    pub fn open(save_dir: &std::path::Path) -> rusqlite::Result<Self> {
        let _ = std::fs::create_dir_all(save_dir);
        let conn = rusqlite::Connection::open(save_dir.join("request-logs.db"))?;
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
        let store = Self { conn: Mutex::new(conn), inserted_since_rotate: Mutex::new(0) };
        store.rotate_now();
        Ok(store)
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
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for entry in &prepared {
            tx.prepare(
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
            tx.prepare(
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
        {
            let mut since = self.inserted_since_rotate.lock().unwrap();
            *since += n as i64;
        }
        if *self.inserted_since_rotate.lock().unwrap() >= ROTATE_EVERY_N_ROWS {
            self.rotate_now();
        }
        Ok(n)
    }

    fn rotate_now(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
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
        );
        let _ = conn.execute(
            "DELETE FROM requests WHERE id IN (
                SELECT id FROM (
                    SELECT id, SUM(size_bytes) OVER (ORDER BY id DESC) AS running
                    FROM requests WHERE source = 'plugin'
                ) WHERE running > ?1
            )",
            params![MAX_PLUGIN_BYTES],
        );
        *self.inserted_since_rotate.lock().unwrap() = 0;
    }

    fn request_where(query: &Value) -> (String, Vec<rusqlite::types::Value>) {
        let mut conditions = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        let csv = |field: &str| -> Option<Vec<String>> {
            query.get(field)?.as_str().map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect())
        };
        if let Some(categories) = csv("categories") {
            let placeholders = vec!["?"; categories.len()].join(",");
            conditions.push(format!("category IN ({placeholders})"));
            params.extend(categories.into_iter().map(Into::into));
        }
        if let Some(sources) = csv("sources") {
            let placeholders = vec!["?"; sources.len()].join(",");
            conditions.push(format!("source IN ({placeholders})"));
            params.extend(sources.into_iter().map(Into::into));
        }
        if let Some(chat_id) = query.get("chatId").and_then(|v| v.as_str()) {
            conditions.push("chat_id = ?".into());
            params.push(chat_id.to_string().into());
        }
        if query.get("successOnly").and_then(|v| v.as_bool()) == Some(true) {
            conditions.push("success = 1".into());
        }
        if query.get("failedOnly").and_then(|v| v.as_bool()) == Some(true) {
            conditions.push("success = 0".into());
        }
        if let Some(since) = query.get("since").and_then(|v| v.as_f64()) {
            conditions.push("timestamp >= ?".into());
            params.push((since as i64).into());
        }
        if let Some(until) = query.get("until").and_then(|v| v.as_f64()) {
            conditions.push("timestamp <= ?".into());
            params.push((until as i64).into());
        }
        if let Some(before_id) = query.get("beforeId").and_then(|v| v.as_f64()) {
            conditions.push("id < ?".into());
            params.push((before_id as i64).into());
        }
        let where_sql = if conditions.is_empty() { String::new() } else { format!("WHERE {}", conditions.join(" AND ")) };
        (where_sql, params)
    }

    pub fn query(&self, query: &Value, with_bodies: bool) -> Value {
        let (where_sql, params) = Self::request_where(query);
        let limit = query.get("limit").and_then(|v| v.as_f64()).map(|f| f as i64).unwrap_or(500).clamp(1, 5000);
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
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare(&sql) {
            Ok(stmt) => stmt,
            Err(_) => return json!([]),
        };
        let mut rows = stmt.query(rusqlite::params_from_iter(params.into_iter().chain(std::iter::once(limit.into())))).unwrap();
        let mut out = Vec::new();
        while let Ok(Some(row)) = rows.next() {
            out.push(row_to_value(row, with_bodies));
        }
        json!(out)
    }

    pub fn count(&self, query: &Value) -> i64 {
        let (where_sql, params) = Self::request_where(query);
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("SELECT COUNT(*) FROM requests {where_sql}"),
            rusqlite::params_from_iter(params),
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn get(&self, id: i64) -> Option<Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT * FROM requests WHERE id = ?").ok()?;
        let mut rows = stmt.query(params![id]).ok()?;
        rows.next().ok().and_then(|r| r).map(|row| row_to_value(row, true))
    }

    pub fn clear(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM requests", [])?;
        conn.execute("DELETE FROM usage", [])?;
        Ok(())
    }

    pub fn clear_bodies(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM requests", [])?;
        Ok(())
    }

    pub fn clear_usage(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM usage", [])?;
        Ok(())
    }

    fn usage_where(query: &Value) -> (String, Vec<rusqlite::types::Value>) {
        let mut conditions = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        let csv = |field: &str| -> Option<Vec<String>> {
            query.get(field)?.as_str().map(|s| s.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect())
        };
        if let Some(categories) = csv("categories") {
            let placeholders = vec!["?"; categories.len()].join(",");
            conditions.push(format!("category IN ({placeholders})"));
            params.extend(categories.into_iter().map(Into::into));
        }
        if let Some(sources) = csv("sources") {
            let placeholders = vec!["?"; sources.len()].join(",");
            conditions.push(format!("source IN ({placeholders})"));
            params.extend(sources.into_iter().map(Into::into));
        }
        if let Some(models) = csv("models") {
            let placeholders = vec!["?"; models.len()].join(",");
            conditions.push(format!("model IN ({placeholders})"));
            params.extend(models.into_iter().map(Into::into));
        }
        if let Some(since) = query.get("since").and_then(|v| v.as_f64()) {
            conditions.push("timestamp >= ?".into());
            params.push((since as i64).into());
        }
        if let Some(until) = query.get("until").and_then(|v| v.as_f64()) {
            conditions.push("timestamp <= ?".into());
            params.push((until as i64).into());
        }
        if query.get("successOnly").and_then(|v| v.as_bool()) == Some(true) {
            conditions.push("success = 1".into());
        }
        let where_sql = if conditions.is_empty() { String::new() } else { format!("WHERE {}", conditions.join(" AND ")) };
        (where_sql, params)
    }

    pub fn usage(&self, query: &Value) -> Value {
        let (where_sql, params) = Self::usage_where(query);
        let conn = self.conn.lock().unwrap();
        let sums = |sql: &str, params: Vec<rusqlite::types::Value>| -> Value {
            conn.prepare(sql)
                .and_then(|mut stmt| {
                    let row = stmt.query_row(rusqlite::params_from_iter(params), |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, Option<i64>>(5)?, r.get::<_, Option<f64>>(6)?))
                    })?;
                    Ok(json!({
                        "requests": row.0,
                        "failed": row.1,
                        "inputTokens": row.2.unwrap_or(0),
                        "outputTokens": row.3.unwrap_or(0),
                        "cachedTokens": row.4.unwrap_or(0),
                        "reasoningTokens": row.5.unwrap_or(0),
                        "avgDurationMs": row.6.map(|f| f.round() as i64),
                    }))
                })
                .unwrap_or(json!({ "requests": 0 }))
        };
        let totals = sums(
            &format!("SELECT COUNT(*), SUM(CASE WHEN success=0 THEN 1 ELSE 0 END), SUM(input_tokens), SUM(output_tokens), SUM(cached_tokens), SUM(reasoning_tokens), AVG(duration_ms) FROM usage {where_sql}"),
            params.clone(),
        );
        let by_day: Vec<Value> = conn
            .prepare(&format!(
                "SELECT day, COUNT(*), SUM(CASE WHEN success=0 THEN 1 ELSE 0 END), SUM(input_tokens), SUM(output_tokens), SUM(cached_tokens), SUM(reasoning_tokens), AVG(duration_ms) FROM usage {where_sql} GROUP BY day ORDER BY day DESC LIMIT 365"
            ))
            .and_then(|mut stmt| {
                let rows = stmt.query_map(rusqlite::params_from_iter(params.clone()), |r| {
                    Ok(json!({
                        "day": r.get::<_, String>(0)?,
                        "requests": r.get::<_, i64>(1)?,
                        "failed": r.get::<_, i64>(2)?,
                        "inputTokens": r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        "outputTokens": r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        "cachedTokens": r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        "reasoningTokens": r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                        "avgDurationMs": r.get::<_, Option<f64>>(7)?.map(|f| f.round() as i64),
                    }))
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default();
        let by_model: Vec<Value> = conn
            .prepare(&format!(
                "SELECT model, COUNT(*), SUM(CASE WHEN success=0 THEN 1 ELSE 0 END), SUM(input_tokens), SUM(output_tokens), SUM(cached_tokens), SUM(reasoning_tokens), AVG(duration_ms) FROM usage {where_sql} GROUP BY model ORDER BY 2 DESC LIMIT 50"
            ))
            .and_then(|mut stmt| {
                let rows = stmt.query_map(rusqlite::params_from_iter(params.clone()), |r| {
                    Ok(json!({
                        "model": r.get::<_, Option<String>>(0)?,
                        "requests": r.get::<_, i64>(1)?,
                        "failed": r.get::<_, i64>(2)?,
                        "inputTokens": r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        "outputTokens": r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        "cachedTokens": r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        "reasoningTokens": r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                        "avgDurationMs": r.get::<_, Option<f64>>(7)?.map(|f| f.round() as i64),
                    }))
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default();
        let by_source: Vec<Value> = conn
            .prepare(&format!(
                "SELECT source, COUNT(*), SUM(CASE WHEN success=0 THEN 1 ELSE 0 END), SUM(input_tokens), SUM(output_tokens), SUM(cached_tokens), SUM(reasoning_tokens), AVG(duration_ms) FROM usage {where_sql} GROUP BY source ORDER BY 2 DESC"
            ))
            .and_then(|mut stmt| {
                let rows = stmt.query_map(rusqlite::params_from_iter(params.clone()), |r| {
                    Ok(json!({
                        "source": r.get::<_, String>(0)?,
                        "requests": r.get::<_, i64>(1)?,
                        "failed": r.get::<_, i64>(2)?,
                        "inputTokens": r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        "outputTokens": r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        "cachedTokens": r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        "reasoningTokens": r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                        "avgDurationMs": r.get::<_, Option<f64>>(7)?.map(|f| f.round() as i64),
                    }))
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default();
        json!({
            "total": totals,
            "byDay": by_day,
            "byModel": by_model,
            "bySource": by_source,
        })
    }

    pub fn storage_stats(&self) -> Value {
        let conn = self.conn.lock().unwrap();
        let stats = |sql: &str| -> Value {
            conn.prepare(sql)
                .and_then(|mut stmt| {
                    let row = stmt.query_row([], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?))
                    })?;
                    Ok(json!({ "rows": row.0, "bytes": row.1.unwrap_or(0), "oldest": row.2 }))
                })
                .unwrap_or(json!({ "rows": 0 }))
        };
        json!({
            "requests": stats("SELECT COUNT(*), SUM(size_bytes), MIN(timestamp) FROM requests"),
            "usage": stats("SELECT COUNT(*), SUM(input_tokens + output_tokens), MIN(timestamp) FROM usage"),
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

pub fn usage_dimensions() -> Value {
    json!({ "categories": CATEGORIES, "sources": SOURCES, "routes": ROUTES })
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
        assert_eq!(usage["byModel"][0]["requests"], 1);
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
}