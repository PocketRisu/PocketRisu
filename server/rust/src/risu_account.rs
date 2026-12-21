//! risu-account-import.cjs port: download a risuai.xyz account into a staging
//! folder, then apply it through the regular backup import.
//!
//! States: idle → preparing → ready → downloading → downloaded → applying →
//! idle. `downloading` can also end in `paused` or `needs-login`; both resume
//! from the staged files. The token lives in memory only.

use crate::backups;
use crate::risu_save::{decode_risu_save_with, encode_risu_save_compressed};
use crate::state::AppState;
use flate2::read::GzDecoder;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const DEFAULT_ACCOUNT_URL: &str = "https://sv.risuai.xyz";
const COLD_STORAGE_HEADER: &str = "\u{ef01}COLDSTORAGE\u{ef01}";
const PLUGIN_STORAGE_INDEX_TYPE: &str = "risu-plugin-storage-index";
const DATABASE_KEY: &str = "database/database.bin";
const REQUEST_TIMEOUT_MS: u64 = 120_000;
const MAX_LISTED_MISSING: usize = 200;
const REMOTE_CHARACTER_TYPES: [u8; 2] = [2, 7];
const MAX_COLD_ITEM_BYTES: usize = 512 * 1024 * 1024;
/// risu-account-import.cjs MAX_STAGED_BYTES: everything the import may keep on
/// disk, counted over the whole staging tree before every write, so a staged
/// download from before a restart is still held to the same quota.
const MAX_STAGED_BYTES: u64 = 1024 * 1024 * 1024;
/// risu-account-import.cjs `maxBytes`: one account response, checked against
/// Content-Length before the body is read and again while it streams.
const MAX_RESPONSE_BYTES: u64 = 100 * 1024 * 1024;
const DISK_RESERVE_BYTES: u64 = 256 * 1024 * 1024;
const RETRY_DELAYS_MS: [u64; 3] = [2000, 5000, 15000];
const MAX_RETRY_AFTER_MS: u64 = 60_000;

#[derive(Debug, Clone)]
pub struct AccountError {
    pub message: String,
    pub code: String,
    pub status: u16,
}

impl AccountError {
    fn new(message: &str, code: &str, status: u16) -> Self {
        Self { message: message.to_string(), code: code.to_string(), status }
    }
}

fn now_ms() -> u128 {
    // state::now_ms() is already the wall-clock epoch in milliseconds; adding
    // UNIX_EPOCH.elapsed() on top of it reported twice the current time.
    crate::state::now_ms() as u128
}

/// risu-account-import.cjs assertStagingLimit: total size of everything already
/// staged (plus what is about to be written) must stay under MAX_STAGED_BYTES,
/// and anything in the staging tree that is not a plain file or directory is
/// rejected.
fn assert_staging_limit(root: &Path, additional_bytes: u64) -> Result<(), AccountError> {
    let too_large = || AccountError::new("Account staging exceeds size limit", "ACCOUNT_STAGING_TOO_LARGE", 413);
    let invalid = |detail: String| AccountError::new(&detail, "ACCOUNT_STAGING_INVALID", 400);
    let mut total = additional_bytes;
    let mut stack = vec![root.to_path_buf()];
    while let Some(entry) = stack.pop() {
        let meta = match std::fs::symlink_metadata(&entry) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(invalid(format!("Account staging: {error}"))),
        };
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&entry) {
                for child in entries.flatten() {
                    stack.push(child.path());
                }
            }
            continue;
        }
        if !meta.is_file() {
            return Err(invalid("Invalid staged file".to_string()));
        }
        total = total.saturating_add(meta.len());
        if total > MAX_STAGED_BYTES {
            return Err(too_large());
        }
    }
    Ok(())
}

fn safe_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 200
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().enumerate().all(|(i, b)| i == 0 || b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_' || *b == b'-')
}

fn hashed_asset(name: &str) -> Option<&str> {
    let (hash, ext) = name.split_once('.')?;
    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) && !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(hash)
    } else {
        None
    }
}

fn token_pattern_ok(value: &str) -> bool {
    let len = value.chars().count();
    (8..=4096).contains(&len) && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn assets_prefix(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| s.starts_with("assets/"))
}

fn add_character_assets(character: &Value, add: &mut dyn FnMut(&str)) {
    let Some(obj) = character.as_object() else { return };
    if let Some(v) = obj.get("image") {
        add(v.as_str().unwrap_or(""));
    }
    for emotion in obj.get("emotionImages").and_then(|e| e.as_array()).unwrap_or(&Vec::new()) {
        if let Some(v) = emotion.get(1) {
            add(v.as_str().unwrap_or(""));
        }
    }
    if obj.get("type").and_then(|t| t.as_str()) == Some("group") {
        return;
    }
    for asset in obj.get("additionalAssets").and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
        if let Some(v) = asset.get(1) {
            add(v.as_str().unwrap_or(""));
        }
    }
    if let Some(files) = obj.get("vits").and_then(|v| v.get("files")).and_then(|f| f.as_object()) {
        for file in files.values() {
            if let Some(s) = file.as_str() {
                add(s);
            }
        }
    }
    for asset in obj.get("ccAssets").and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
        if let Some(v) = asset.get("uri") {
            if let Some(s) = v.as_str() {
                add(s);
            }
        }
    }
}

/// Everything a full account backup carries besides the database.
fn list_account_asset_keys(db: &Value) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut add = |value: &Value| {
        if let Some(key) = assets_prefix(value) {
            if !keys.iter().any(|k| k == key) {
                keys.push(key.to_string());
            }
        }
    };
    if let Some(v) = db.get("customBackground") {
        add(v);
    }
    if let Some(v) = db.get("userIcon") {
        add(v);
    }
    for character in db.get("characters").and_then(|c| c.as_array()).unwrap_or(&Vec::new()) {
        add_character_assets(character, &mut |v| add(&Value::String(v.to_string())));
    }
    for module in db.get("modules").and_then(|m| m.as_array()).unwrap_or(&Vec::new()) {
        for asset in module.get("assets").and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
            if let Some(v) = asset.get(1) {
                add(v);
            }
        }
        if let Some(v) = module.get("icon") {
            add(v);
        }
    }
    for persona in db.get("personas").and_then(|p| p.as_array()).unwrap_or(&Vec::new()) {
        if let Some(v) = persona.get("icon") {
            add(v);
        }
        let embedded = persona.get("embeddedModule");
        for asset in embedded.and_then(|e| e.get("assets")).and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
            if let Some(v) = asset.get(1) {
                add(v);
            }
        }
        if let Some(v) = embedded.and_then(|e| e.get("icon")) {
            add(v);
        }
    }
    for item in db.get("characterOrder").and_then(|c| c.as_array()).unwrap_or(&Vec::new()) {
        if let Some(v) = item.get("imgFile") {
            add(v);
        }
    }
    keys
}

fn list_account_plugin_cold_keys(db: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    let storage = db.get("pluginCustomStorage");
    if let Some(cold) = storage.and_then(|s| s.get("_coldplugin")).and_then(|c| c.as_object()) {
        for value in cold.values() {
            if let Some(id) = value.as_str().filter(|s| !s.is_empty()) {
                keys.push(id.to_string());
            }
        }
    }
    if let Some(pointer) = storage.and_then(|s| s.get("_coldpluginIndex")).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        keys.push(pointer.to_string());
    }
    keys
}

fn list_account_cold_keys(db: &Value) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut add = |id: &str| {
        if !id.is_empty() && !keys.iter().any(|k| k == id) {
            keys.push(id.to_string());
        }
    };
    for character in db.get("characters").and_then(|c| c.as_array()).unwrap_or(&Vec::new()) {
        if let Some(cold) = character.get("coldstorage").and_then(|c| c.as_str()) {
            add(cold);
            for id in character.get("coldStoragedChats").and_then(|c| c.as_array()).unwrap_or(&Vec::new()) {
                if let Some(id) = id.as_str() {
                    add(id);
                }
            }
        }
        for chat in character.get("chats").and_then(|c| c.as_array()).unwrap_or(&Vec::new()) {
            let data = chat.get("message").and_then(|m| m.as_array()).and_then(|m| m.first()).and_then(|m| m.get("data"));
            if let Some(data) = data.and_then(|d| d.as_str()) {
                if let Some(rest) = data.strip_prefix(COLD_STORAGE_HEADER) {
                    add(rest);
                }
            }
        }
    }
    for id in list_account_plugin_cold_keys(db) {
        add(&id);
    }
    keys
}

fn is_valid_cold_item(item: Option<&Value>, is_plugin_storage: bool) -> bool {
    let Some(item) = item else { return false };
    if is_plugin_storage {
        return true;
    }
    item.as_array().is_some()
        || item.get("character").is_some()
        || item.get("message").is_some()
}

fn list_plugin_index_cold_keys(item: &Value) -> Vec<String> {
    if item.get("type").and_then(|t| t.as_str()) != Some(PLUGIN_STORAGE_INDEX_TYPE) {
        return Vec::new();
    }
    item.get("entries")
        .and_then(|e| e.as_array())
        .map(|entries| entries.iter().filter_map(|e| e.get("l").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string)).collect())
        .unwrap_or_default()
}

/// Cold items arrive gzipped; plain JSON is accepted too.
fn parse_cold_item(buffer: &[u8]) -> Option<Value> {
    let mut decompressed = Vec::new();
    if GzDecoder::new(buffer).take(MAX_COLD_ITEM_BYTES as u64).read_to_end(&mut decompressed).is_ok() {
        if let Ok(value) = serde_json::from_slice::<Value>(&decompressed) {
            return Some(value);
        }
    }
    serde_json::from_slice::<Value>(buffer).ok()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_of(value: &str) -> String {
    value.bytes().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Copy, Debug)]
struct Progress {
    done: u64,
    total: Option<u64>,
    bytes: u64,
    phase: Option<&'static str>,
}

impl Progress {
    fn json(&self) -> Value {
        json!({ "phase": self.phase, "done": self.done, "total": self.total, "bytes": self.bytes })
    }
    fn plain(&self) -> Value {
        json!({ "done": self.done, "total": self.total, "bytes": self.bytes })
    }
}

#[derive(Clone, Debug)]
struct Steps {
    cold: Progress,
    assets: Progress,
    apply: Option<Progress>,
}

impl Steps {
    fn json(&self) -> Value {
        json!({
            "cold": self.cold.plain(),
            "assets": self.assets.plain(),
            "apply": self.apply.as_ref().map(|p| p.plain()),
        })
    }
}

struct Job {
    account_id: String,
    assets: Vec<String>,
    asset_set: HashSet<String>,
    cold: Vec<String>,
    plugin_cold: HashSet<String>,
    summary: Value,
    phase: Option<String>,
    steps: Option<Steps>,
    missing: Vec<Value>,
    abort: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Clone)]
struct Started {
    account_id: String,
    started_at: u128,
    summary: Option<Value>,
    files: Option<u64>,
}

struct Preparing {
    abort: CancellationToken,
    progress: Progress,
    handle: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Clone)]
struct ErrInfo {
    message: String,
    code: Option<String>,
}

struct Inner {
    state: String,
    token: Option<String>,
    job: Option<Job>,
    preparing: Option<Preparing>,
    cancelling: bool,
    last_error: Option<ErrInfo>,
    last_result: Option<Value>,
    started: Option<Started>,
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: Vec<u8>,
    retry_after: Option<String>,
    unreadable: bool,
}

pub struct RisuAccountImport {
    inner: tokio::sync::Mutex<Inner>,
    blocking: std::sync::atomic::AtomicBool,
    next_request_at: std::sync::atomic::AtomicU64,
    /// risu-account-import.cjs `downloadedBytes`: bytes streamed from the
    /// account since the last prepare, held against MAX_STAGED_BYTES.
    downloaded_bytes: std::sync::atomic::AtomicU64,
    base_url: String,
    origin: String,
    gap_ms: u64,
    staging: PathBuf,
    save_dir: PathBuf,
    state: std::sync::OnceLock<Arc<AppState>>,
    /// The account API is called with `redirect: 'manual'` in Node, so a 3xx is
    /// an unexpected status rather than something to follow.
    http: std::sync::OnceLock<reqwest::Client>,
}

fn assets_dir(staging: &Path) -> PathBuf {
    staging.join("assets")
}
fn cold_dir(staging: &Path) -> PathBuf {
    staging.join("cold")
}

fn write_file_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    // risu-account-import.cjs: staged files hold account data (0600).
    let write = || -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&temp)?;
        std::io::Write::write_all(&mut f, data)?;
        std::fs::rename(&temp, path)
    };
    if let Err(err) = write() {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    Ok(())
}

fn read_staged_meta(path: &Path) -> Option<Value> {
    serde_json::from_slice::<Value>(&std::fs::read(path).ok()?).ok()
}

fn count_staged_files(assets: &Path, cold: &Path) -> u64 {
    let mut count = 0u64;
    for dir in [assets, cold] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            count += entries.flatten().filter(|e| !e.file_name().to_string_lossy().ends_with(".tmp")).count() as u64;
        }
    }
    count
}

fn staged_asset_matches(assets: &Path, name: &str) -> bool {
    let Some(hash) = hashed_asset(name) else { return false };
    std::fs::read(assets.join(name)).map(|data| sha256_hex(&data) == hash).unwrap_or(false)
}

fn read_staged_cold(cold: &Path, id: &str) -> Option<Value> {
    parse_cold_item(&std::fs::read(cold.join(id)).ok()?)
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

impl RisuAccountImport {
    pub fn new(save_dir: &Path) -> Arc<Self> {
        let base_url = std::env::var("POCKETRISU_RISU_ACCOUNT_URL").unwrap_or_else(|_| DEFAULT_ACCOUNT_URL.to_string());
        let gap_ms = std::env::var("POCKETRISU_RISU_ACCOUNT_GAP_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(1000);
        let staging = save_dir.join("account_import_staging");
        // A restart forgets the token and the plan: a started import waits for
        // a login to the same account, files of one never started are dropped.
        let meta_path = staging.join("meta.json");
        let meta = read_staged_meta(&meta_path);
        let started = meta.as_ref().and_then(|m| m.get("startedAt")).and_then(|v| v.as_u64()).map(|started_at| {
            Started {
                account_id: meta.as_ref().and_then(|m| m.get("accountId")).and_then(|v| v.as_str()).unwrap_or("").to_string(),
                started_at: started_at as u128,
                summary: meta.as_ref().and_then(|m| m.get("summary")).filter(|s| !s.is_null()).cloned(),
                files: meta.as_ref().and_then(|m| m.get("files")).and_then(|v| v.as_u64()),
            }
        });
        // risu-account-import.cjs: with no started import, any staging left
        // behind (including one whose meta.json is missing or corrupt) is an
        // orphan and is dropped.
        if started.is_none() && staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        let last_error = started.as_ref().map(|_| ErrInfo {
            message: "The server restarted during the import. Log in again to continue.".to_string(),
            code: Some("ACCOUNT_IMPORT_INTERRUPTED".to_string()),
        });
        let is_blocking = started.is_some();
        Arc::new(Self {
            inner: tokio::sync::Mutex::new(Inner {
                state: if started.is_some() { "needs-login".to_string() } else { "idle".to_string() },
                token: None,
                job: None,
                preparing: None,
                cancelling: false,
                last_error,
                last_result: None,
                started,
            }),
            blocking: std::sync::atomic::AtomicBool::new(is_blocking),
            next_request_at: std::sync::atomic::AtomicU64::new(0),
            downloaded_bytes: std::sync::atomic::AtomicU64::new(0),
            origin: url_origin(&base_url),
            base_url,
            gap_ms,
            staging,
            save_dir: save_dir.to_path_buf(),
            state: std::sync::OnceLock::new(),
            http: std::sync::OnceLock::new(),
        })
    }

    pub fn set_state(&self, state: Arc<AppState>) {
        let _ = self.state.set(state);
    }

    pub fn is_blocking(&self) -> bool {
        self.blocking.load(Ordering::Acquire)
    }

    pub fn config(&self) -> Value {
        json!({ "loginUrl": format!("{}/hub/login", self.base_url), "loginOrigin": self.origin })
    }

    pub async fn status(&self) -> Value {
        let (snapshot, staged_ctx) = {
            let inner = self.inner.lock().await;
            let job = inner.job.as_ref();
            let started = inner.started.as_ref();
            let steps = job.and_then(|j| j.steps.as_ref());
            let remaining = if inner.state == "downloading" {
                steps.map(|s| estimate_seconds(
                    s.cold.total.unwrap_or(0).saturating_sub(s.cold.done) + s.assets.total.unwrap_or(0).saturating_sub(s.assets.done),
                    self.gap_ms,
                ))
            } else {
                None
            };
            let staged_ctx = if started.is_some() && job.is_none() {
                Some(started.and_then(|s| s.files))
            } else {
                None
            };
            let snap = json!({
                "state": inner.state,
                "blocking": started.is_some(),
                "error": inner.last_error.as_ref().map(|e| json!({ "message": e.message, "code": e.code })),
                "accountId": job.map(|j| j.account_id.clone()).or_else(|| started.map(|s| s.account_id.clone())),
                "summary": job.map(|j| j.summary.clone()).or_else(|| started.and_then(|s| s.summary.clone())),
                "progress": inner.preparing.as_ref().map(|p| p.progress.json()),
                "phase": job.and_then(|j| j.phase.clone()),
                "steps": steps.map(|s| s.json()),
                "remainingSeconds": remaining,
                "missingCount": job.map(|j| j.missing.len()).unwrap_or(0),
                "missing": job.map(|j| j.missing.iter().take(MAX_LISTED_MISSING).cloned().collect::<Vec<_>>()).unwrap_or_default(),
                "result": inner.last_result.clone(),
            });
            (snap, staged_ctx)
        };
        let staged = match staged_ctx {
            Some(total) => {
                let staging = self.staging.clone();
                let files = tokio::task::spawn_blocking(move || count_staged_files(&assets_dir(&staging), &cold_dir(&staging)))
                    .await
                    .unwrap_or(0);
                Some(json!({ "files": files, "total": total }))
            }
            None => None,
        };
        let mut out = snapshot;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("staged".into(), staged.unwrap_or(Value::Null));
        }
        out
    }
}

fn estimate_seconds(requests: u64, gap_ms: u64) -> u64 {
    requests.saturating_mul(gap_ms + 700).div_ceil(1000)
}

fn url_origin(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or (("https", url));
    let host = rest.split('/').next().unwrap_or(rest);
    format!("{scheme}://{host}")
}

// ── Requests ─────────────────────────────────────────────────────────────────

fn aborted_error() -> AccountError {
    AccountError::new("aborted", "ACCOUNT_ABORTED", 400)
}

fn pause_for(ms: u128, abort: &CancellationToken) -> Result<(), AccountError> {
    if abort.is_cancelled() {
        return Err(aborted_error());
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        let dur = Duration::from_millis(ms.min(u64::MAX as u128) as u64);
        return futures::executor::block_on(async {
            tokio::select! {
                biased;
                _ = abort.cancelled() => Err(aborted_error()),
                _ = tokio::time::sleep(dur) => Ok(()),
            }
        });
    }
    let mut left = ms;
    while left > 0 {
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        let step = left.min(50);
        std::thread::sleep(Duration::from_millis(step as u64));
        left -= step;
    }
    if abort.is_cancelled() {
        return Err(aborted_error());
    }
    Ok(())
}

fn parse_retry_after(value: Option<&str>) -> Option<u128> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<f64>() {
        if seconds.is_finite() && seconds >= 0.0 {
            return Some((seconds * 1000.0) as u128);
        }
    }
    // An HTTP date: only the second-resolution forms matter here.
    let at = http_date_ms(value)?;
    Some(at.saturating_sub(now_ms()))
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn http_date_ms(value: &str) -> Option<u128> {
    // "Wed, 21 Oct 2015 07:28:00 GMT"
    let mut parts = value
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|s| !s.is_empty());
    let _: &str = parts.next()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let month_name = parts.next()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|m| *m == month_name)? as u32
        + 1;
    let year: u32 = parts.next()?.parse().ok()?;
    if year < 1970 || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let mut time = parts.next()?.split(':');
    let hour: u32 = time.next()?.parse().ok()?;
    let minute: u32 = time.next()?.parse().ok()?;
    let second_raw: u32 = time.next()?.parse().ok()?;
    if time.next().is_some() || hour > 23 || minute > 59 || second_raw > 60 {
        return None;
    }
    if let Some(tz) = parts.next() {
        if !tz.eq_ignore_ascii_case("GMT") && !tz.eq_ignore_ascii_case("UTC") {
            return None;
        }
        if parts.next().is_some() {
            return None;
        }
    }
    civil_to_epoch_ms(year, month, day, hour, minute, second_raw.min(59))
}

fn civil_to_epoch_ms(y: u32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> Option<u128> {
    // Days since 1970-01-01 (Howard Hinnant's algorithm).
    let y = if m <= 2 { y.checked_sub(1)? } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    Some(((days as u128) * 86_400_000) + (hh as u128) * 3_600_000 + (mm as u128) * 60_000 + (ss as u128) * 1000)
}

impl RisuAccountImport {
    /// `redirect: 'manual'` parity with the Node client: a 3xx answer is
    /// reported to the caller as an unexpected status, never followed.
    fn http_client(&self) -> reqwest::Client {
        self.http
            .get_or_init(|| {
                crate::state::configure_outbound_tls(
                    reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none()),
                )
                .build()
                .expect("failed to build risu account reqwest client")
            })
            .clone()
    }

    /// One request at a time, starting at least `gap_ms` after the previous
    /// one ended.
    fn request(&self, url_path: &str, headers: &[(&str, &str)], abort: &CancellationToken) -> Result<Response, AccountError> {
        let token = self.inner.blocking_lock().token.clone().unwrap_or_default();
        let wait = (self.next_request_at.load(Ordering::Relaxed) as u128).saturating_sub(now_ms());
        if wait > 0 {
            pause_for(wait, abort)?;
        }
        let result = self.request_once(url_path, headers, &token, abort);
        // Node advances the pacing window in a `finally`: a failed request
        // still spaces out the next one.
        self.next_request_at.store((now_ms() + self.gap_ms as u128) as u64, Ordering::Relaxed);
        result
    }

    fn request_once(
        &self,
        url_path: &str,
        headers: &[(&str, &str)],
        token: &str,
        abort: &CancellationToken,
    ) -> Result<Response, AccountError> {
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        let client = self.http_client();
        let mut req = client
            .get(format!("{}{url_path}", self.base_url))
            .header("x-risu-auth", token)
            .timeout(Duration::from_millis(REQUEST_TIMEOUT_MS));
        for (key, value) in headers {
            req = req.header(*key, *value);
        }
        // Runs on a blocking thread: the client's own runtime drives it.
        let resp = futures::executor::block_on(async {
            tokio::select! {
                biased;
                _ = abort.cancelled() => Err(aborted_error()),
                res = req.send() => res.map_err(|e| {
                    AccountError::new(&redact(&e.to_string(), token), "ACCOUNT_REQUEST_FAILED", 424)
                }),
            }
        })?;
        let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
        let status = resp.status().as_u16();
        // Content-Length is checked before a single byte is buffered, so an
        // oversized answer is refused instead of allocated.
        let declared = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite());
        if let Some(declared) = declared {
            let declared = declared.max(0.0) as u64;
            let staged = self.downloaded_bytes.load(Ordering::Relaxed);
            if declared > MAX_RESPONSE_BYTES || staged.saturating_add(declared) > MAX_STAGED_BYTES {
                drop(resp);
                return Err(AccountError::new("Account response exceeds size limit", "ACCOUNT_RESPONSE_TOO_LARGE", 413));
            }
        }
        let mut body: Vec<u8> = Vec::new();
        let mut total = 0u64;
        let mut stream = resp.bytes_stream();
        loop {
            let chunk = futures::executor::block_on(async {
                tokio::select! {
                    biased;
                    _ = abort.cancelled() => Err(aborted_error()),
                    item = futures::stream::StreamExt::next(&mut stream) => match item {
                        Some(Ok(chunk)) => Ok(Some(chunk)),
                        Some(Err(err)) => Err(AccountError::new(
                            &redact(&format!("body read failed: {err}"), token),
                            "ACCOUNT_REQUEST_FAILED",
                            424,
                        )),
                        None => Ok(None),
                    }
                }
            })?;
            let Some(chunk) = chunk else { break };
            total += chunk.len() as u64;
            let staged = self.downloaded_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed) + chunk.len() as u64;
            if total > MAX_RESPONSE_BYTES || staged > MAX_STAGED_BYTES {
                // Dropping the stream cancels the rest of the body.
                return Err(AccountError::new("Account response exceeds size limit", "ACCOUNT_RESPONSE_TOO_LARGE", 413));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Response { status, body, retry_after, unreadable: false })
    }
}

fn redact(message: &str, token: &str) -> String {
    if token.is_empty() {
        return message.to_string();
    }
    message.replace(token, "<token>")
}

impl RisuAccountImport {
    fn read_key(&self, key: &str, suffix: bool, abort: &CancellationToken) -> Result<Response, AccountError> {
        let path = if suffix {
            format!("/api/account/read/{}|{}", hex_of(key), uuid())
        } else {
            format!("/api/account/read/{}", hex_of(key))
        };
        self.request(&path, &[("x-risu-key", key), ("x-risu-save-date", "0")], abort)
    }

    fn read_cold(&self, id: &str, abort: &CancellationToken) -> Result<Response, AccountError> {
        self.request("/hub/account/coldstorage", &[("x-risu-key", id)], abort)
    }

    fn with_retry(
        &self,
        label: &str,
        mut send: impl FnMut() -> Result<Response, AccountError>,
        mut check: Option<&mut dyn FnMut(&Response) -> bool>,
        abort: &CancellationToken,
    ) -> Result<Response, AccountError> {
        for attempt in 0.. {
            let mut result: Option<Response> = None;
            let mut failure: Option<AccountError> = None;
            let mut bad_content = false;
            match send() {
                Ok(resp) => {
                    if resp.status == 200 {
                        if let Some(check) = check.as_mut() {
                            if !check(&resp) {
                                bad_content = true;
                            }
                        }
                    }
                    result = Some(resp);
                }
                Err(err) => {
                    // Node rethrows an abort and every AccountImportError; only
                    // transport failures are retried. Retrying a response that
                    // was refused for its size just downloads it again.
                    if abort.is_cancelled() || err.code != "ACCOUNT_REQUEST_FAILED" {
                        return Err(err);
                    }
                    failure = Some(err);
                }
            }
            let retryable = failure.is_some() || bad_content || result.as_ref().map(|r| r.status == 429 || r.status >= 500).unwrap_or(false);
            if !retryable {
                return result.ok_or_else(|| failure.unwrap());
            }
            if attempt >= RETRY_DELAYS_MS.len() {
                if bad_content {
                    let mut resp = result.unwrap();
                    resp.unreadable = true;
                    return Ok(resp);
                }
                let reason = failure.map(|f| f.message).unwrap_or_else(|| format!("HTTP {}", result.as_ref().map(|r| r.status).unwrap_or(0)));
                return Err(AccountError::new(&format!("RisuAI account request failed ({label}): {reason}"), "ACCOUNT_REQUEST_FAILED", 424));
            }
            let Some(&base_delay) = RETRY_DELAYS_MS.get(attempt) else {
                unreachable!()
            };
            let mut delay = base_delay as u128;
            if let Some(retry_after) = parse_retry_after(result.as_ref().and_then(|r| r.retry_after.as_deref())) {
                if retry_after > MAX_RETRY_AFTER_MS as u128 {
                    return Err(AccountError::new(
                        &format!("RisuAI asked to wait {} min before more requests", retry_after.div_ceil(60_000)),
                        "ACCOUNT_RATE_LIMITED",
                        424,
                    ));
                }
                delay = delay.max(retry_after);
            }
            pause_for(delay, abort)?;
        }
        unreachable!()
    }
}

fn uuid() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:013x}{:04x}", now_ms(), n & 0xffff)
}

fn login_expired() -> AccountError {
    AccountError::new("The RisuAI account rejected the login. Log in again to continue.", "ACCOUNT_LOGIN_EXPIRED", 409)
}

fn unexpected_status(label: &str, status: u16) -> AccountError {
    AccountError::new(&format!("RisuAI account returned HTTP {status} ({label})"), "ACCOUNT_REQUEST_FAILED", 424)
}

// ── Prepare ──────────────────────────────────────────────────────────────────

impl RisuAccountImport {
    pub async fn prepare(self: &Arc<Self>, new_token: String, id: Option<String>) -> Result<Value, AccountError> {
        let abort = CancellationToken::new();
        {
            let mut inner = self.inner.lock().await;
            if inner.cancelling || matches!(inner.state.as_str(), "preparing" | "downloading" | "applying") {
                return Err(AccountError::new(
                    &format!("An account import is {}", if inner.cancelling { "cancelling" } else { inner.state.as_str() }),
                    "ACCOUNT_IMPORT_BUSY",
                    409,
                ));
            }
            if inner.started.is_some() && inner.state != "needs-login" {
                return Err(AccountError::new(&format!("Cannot log in again while {}", inner.state), "ACCOUNT_IMPORT_STATE", 409));
            }
            if !token_pattern_ok(&new_token) {
                return Err(AccountError::new("Invalid RisuAI login token", "ACCOUNT_TOKEN_INVALID", 400));
            }
            inner.job = None;
            inner.state = "preparing".to_string();
            inner.last_error = None;
            inner.last_result = None;
            inner.token = Some(new_token.clone());
            self.downloaded_bytes.store(0, Ordering::Relaxed);
            let me = self.clone();
            let spawn_abort = abort.clone();
            let handle = tokio::spawn(async move {
                let worker = me.clone();
                let signal = spawn_abort.clone();
                let outcome = tokio::task::spawn_blocking(move || worker.run_prepare(&signal, id));
                me.finish_prepare(spawn_abort, outcome, new_token).await;
            });
            inner.preparing = Some(Preparing {
                abort,
                progress: Progress { done: 0, total: None, bytes: 0, phase: Some("database") },
                handle: Some(handle),
            });
        }
        Ok(json!({ "ok": true }))
    }

    async fn finish_prepare(
        self: &Arc<Self>,
        abort: CancellationToken,
        outcome: tokio::task::JoinHandle<Result<(Job, Value), AccountError>>,
        new_token: String,
    ) {
        let planned = match outcome.await {
            Ok(inner) => inner,
            Err(e) => Err(AccountError::new(&redact(&e.to_string(), &new_token), "ACCOUNT_PREPARE", 400)),
        };
        let _ = abort;
        let mut inner = self.inner.lock().await;
        if inner.cancelling || inner.state != "preparing" {
            inner.preparing = None;
            return;
        }
        let resume = match planned {
            Ok((job, summary)) => {
                inner.job = Some(job);
                inner.preparing = None;
                inner.state = "ready".to_string();
                let resume = inner.started.is_some();
                if let Some(started) = inner.started.as_mut() {
                    started.summary = Some(summary.clone());
                }
                resume
            }
            Err(error) => {
                inner.last_error = Some(ErrInfo {
                    message: redact(&error.message, &new_token),
                    code: Some(error.code),
                });
                inner.preparing = None;
                inner.token = None;
                inner.state = if inner.started.is_some() { "needs-login" } else { "idle" }.to_string();
                false
            }
        };
        drop(inner);
        // A new login to a started import continues it.
        if resume {
            let _ = self.start_download().await;
        }
    }

    fn run_prepare(&self, abort: &CancellationToken, id: Option<String>) -> Result<(Job, Value), AccountError> {
        // A restart loses the in-memory counter, so a resumed import is held to
        // the quota by what is already on disk (risu-account-import.cjs).
        if self.inner.blocking_lock().started.is_some() {
            assert_staging_limit(&self.staging, 0)?;
        }
        let database = self.with_retry("database", || self.read_key(DATABASE_KEY, true, abort), None, abort)?;
        if database.status == 403 {
            return Err(AccountError::new("The RisuAI account rejected the login.", "ACCOUNT_LOGIN_FAILED", 400));
        }
        if database.status == 204 {
            return Err(AccountError::new(
                "This RisuAI account has no saved data. Turn on \"Save data in account\" in RisuAI first.",
                "ACCOUNT_NO_DATA",
                400,
            ));
        }
        if database.status != 200 {
            return Err(unexpected_status("database", database.status));
        }
        let started = self.inner.blocking_lock().started.clone();
        let plan = if started.is_some() {
            self.read_approved_database(id.as_deref(), &database.body, abort)?
        } else {
            self.read_account_database(id.as_deref(), &database.body, abort)?
        };
        let _db = plan.db.clone();
        let db = plan.db;
        let assets: Vec<String> = list_account_asset_keys(&db);
        let cold = list_account_cold_keys(&db);
        let (assets, skipped_assets): (Vec<String>, Vec<String>) =
            assets.into_iter().partition(|key| safe_name(key.strip_prefix("assets/").unwrap_or(key)));
        let (cold, skipped_cold): (Vec<String>, Vec<String>) = cold.into_iter().partition(|key| safe_name(key));
        let skipped = skipped_assets.len() + skipped_cold.len();
        let assets_dir = assets_dir(&self.staging);
        let cold_dir = cold_dir(&self.staging);

        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        if started.is_none() {
            let meta = read_staged_meta(&self.staging.join("meta.json"));
            let same = meta.as_ref().and_then(|m| m.get("accountId")).and_then(|v| v.as_str()) == Some(plan.account_id.as_str());
            if !same {
                let _ = std::fs::remove_dir_all(&self.staging);
            }
        }
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        let _ = std::fs::create_dir_all(&assets_dir);
        let _ = std::fs::create_dir_all(&cold_dir);
        for dir in [&self.staging, &assets_dir, &cold_dir] {
            crate::db::ensure_private_dir(dir);
        }
        if started.is_none() {
            // encodeRisuSaveLegacy(db, 'compression'): the staged database is
            // stored compressed, the same bytes the account itself holds.
            let encoded = encode_risu_save_compressed(&db);
            if abort.is_cancelled() {
                return Err(aborted_error());
            }
            self.ensure_disk_space(encoded.len() as u64)?;
            self.write_staged_prechecked(&self.staging.join("database.risudat"), &encoded)?;
        }
        let assets_staged = assets.iter().filter(|key| assets_dir.join(key.strip_prefix("assets/").unwrap_or(key)).exists()).count() as u64;
        let cold_staged = cold.iter().filter(|id| cold_dir.join(id).exists()).count() as u64;
        let requests = (assets.len() as u64 - assets_staged) + (cold.len() as u64 - cold_staged);
        let chats: u64 = db
            .get("characters")
            .and_then(|c| c.as_array())
            .map(|chars| chars.iter().map(|c| c.get("chats").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0) as u64).sum())
            .unwrap_or(0);
        let characters = db.get("characters").and_then(|c| c.as_array()).map(|c| c.len()).unwrap_or(0);
        let summary = json!({
            "accountId": plan.account_id,
            "characters": characters,
            "chats": chats,
            "assets": assets.len(),
            "assetsStaged": assets_staged,
            "cold": cold.len(),
            "coldStaged": cold_staged,
            "skipped": skipped,
            "unresolvedRemotes": plan.unresolved_remotes,
            "damaged": plan.damaged_count,
            "damagedNames": plan.damaged_names,
            "estimatedSeconds": estimate_seconds(requests, self.gap_ms),
        });
        let mut meta = json!({ "accountId": plan.account_id, "preparedAt": now_ms() });
        if let Some(started) = started.as_ref() {
            meta.as_object_mut().unwrap().insert("startedAt".into(), json!(started.started_at));
            meta.as_object_mut().unwrap().insert("summary".into(), summary.clone());
            meta.as_object_mut().unwrap().insert("files".into(), json!(started.files));
        }
        let meta_json = serde_json::to_vec(&meta).unwrap();
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        self.write_staged(&self.staging.join("meta.json"), &meta_json)?;
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        let job = Job {
            account_id: plan.account_id.clone(),
            asset_set: assets.iter().cloned().collect(),
            assets,
            cold,
            plugin_cold: list_account_plugin_cold_keys(&db).into_iter().collect(),
            summary: summary.clone(),
            phase: None,
            steps: None,
            missing: Vec::new(),
            abort: CancellationToken::new(),
            handle: None,
        };
        if abort.is_cancelled() {
            job.abort.cancel();
            return Err(aborted_error());
        }
        Ok((job, summary))
    }

    fn ensure_disk_space(&self, bytes: u64) -> Result<(), AccountError> {
        // The staging quota is checked first: free disk says nothing about how
        // much this import itself is allowed to keep.
        assert_staging_limit(&self.staging, bytes)?;
        let (ok, _) = backups::check_disk_space(&self.save_dir, bytes + DISK_RESERVE_BYTES);
        if !ok {
            return Err(AccountError::new("Not enough free disk space to keep downloading", "ACCOUNT_DISK_FULL", 507));
        }
        Ok(())
    }

    /// writeFileAtomic: the staged quota covers every file about to be written.
    fn write_staged(&self, path: &Path, data: &[u8]) -> Result<(), AccountError> {
        assert_staging_limit(&self.staging, data.len() as u64)?;
        self.write_staged_prechecked(path, data)
    }

    fn write_staged_prechecked(&self, path: &Path, data: &[u8]) -> Result<(), AccountError> {
        write_file_atomic(path, data).map_err(|e| AccountError::new(&e.to_string(), "ACCOUNT_STAGING", 400))
    }

    fn set_progress(&self, progress: Progress) {
        if let Some(preparing) = self.inner.blocking_lock().preparing.as_mut() {
            preparing.progress = progress;
        }
    }

    fn read_account_database(&self, id: Option<&str>, body: &[u8], abort: &CancellationToken) -> Result<Plan, AccountError> {
        let mut unresolved = 0u64;
        let mut remote_failure: Option<AccountError> = None;
        let mut resolved: HashSet<String> = HashSet::new();
        let base = self
            .inner
            .blocking_lock()
            .preparing
            .as_ref()
            .map(|p| p.progress)
            .unwrap_or(Progress { done: 0, total: None, bytes: 0, phase: Some("database") });
        let mut progress = base;
        let (mut db, damaged) = {
            let mut errors: Vec<(String, u8, String)> = Vec::new();
            let mut resolve = |name: String, ty: u8| -> Option<Vec<u8>> {
                if remote_failure.is_some() {
                    return None;
                }
                if !safe_name(&name) || !REMOTE_CHARACTER_TYPES.contains(&ty) || resolved.contains(&name) {
                    unresolved += 1;
                    return None;
                }
                resolved.insert(name.clone());
                match self.with_retry(&format!("remote {name}"), || self.read_key(&format!("remotes/{name}.local.bin"), false, abort), None, abort) {
                    Ok(resp) => {
                        progress = Progress { done: progress.done + 1, total: None, bytes: progress.bytes + resp.body.len() as u64, phase: Some("remotes") };
                        self.set_progress(progress);
                        if resp.status == 403 {
                            remote_failure = Some(login_expired());
                            return None;
                        }
                        if resp.status == 204 {
                            unresolved += 1;
                            return None;
                        }
                        if resp.status != 200 {
                            remote_failure = Some(unexpected_status(&format!("remote {name}"), resp.status));
                            return None;
                        }
                        Some(resp.body)
                    }
                    Err(err) => {
                        remote_failure = Some(err);
                        None
                    }
                }
            };
            match decode_risu_save_with(body, Some(&mut resolve), &mut errors) {
                Ok(db) => {
                    // onBlockError: a block the decoder cannot read is left out
                    // of the import and listed so the user sees it before
                    // applying (node names an unnamed block by its type).
                    let damaged: Vec<String> =
                        errors.into_iter().map(|(name, ty, _)| if name.is_empty() { format!("#{ty}") } else { name }).collect();
                    (db, damaged)
                }
                Err(err) => return Err(AccountError::new(&err, "ACCOUNT_DB_UNREADABLE", 422)),
            }
        };
        if let Some(failure) = remote_failure {
            return Err(failure);
        }
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        let readable = db.get("characters").and_then(|c| c.as_array()).is_some() && db.is_object();
        if !readable {
            return Err(AccountError::new("The RisuAI account database could not be read.", "ACCOUNT_DB_UNREADABLE", 422));
        }
        // The account copy of the database carries the RisuAI login in
        // `account`; its id names the account before the member is dropped.
        let account_id: String = id
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| db.get("account").and_then(|a| a.get("id")).and_then(|v| v.as_str()).map(str::to_string))
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect();
        if let Some(map) = db.as_object_mut() {
            map.remove("account");
        }
        Ok(Plan {
            db,
            account_id,
            unresolved_remotes: unresolved,
            damaged_count: damaged.len() as u64,
            damaged_names: damaged.into_iter().take(20).collect(),
        })
    }

    fn read_approved_database(&self, id: Option<&str>, body: &[u8], abort: &CancellationToken) -> Result<Plan, AccountError> {
        let started = self.inner.blocking_lock().started.clone().ok_or_else(|| unexpected_status("approved", 0))?;
        let mut account_id = id.unwrap_or("").to_string();
        if account_id.is_empty() {
            let mut errors: Vec<(String, u8, String)> = Vec::new();
            let account_db = decode_risu_save_with(body, Some(&mut |_name, _ty| None), &mut errors).unwrap_or(Value::Null);
            account_id = account_db.get("account").and_then(|a| a.get("id")).and_then(|v| v.as_str()).unwrap_or("").to_string();
        }
        let account_id: String = account_id.chars().take(100).collect();
        if account_id != started.account_id {
            return Err(AccountError::new("This is not the account the import started with", "ACCOUNT_MISMATCH", 409));
        }
        let db = std::fs::read(self.staging.join("database.risudat")).ok().and_then(|raw| {
            let mut errors: Vec<(String, u8, String)> = Vec::new();
            decode_risu_save_with(&raw, None, &mut errors).ok()
        });
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        let Some(db) = db.filter(|db| db.get("characters").and_then(|c| c.as_array()).is_some()) else {
            return Err(AccountError::new(
                "The downloaded account data cannot be read. Cancel the import and start again.",
                "ACCOUNT_STAGED_UNREADABLE",
                409,
            ));
        };
        let summary = started.summary.clone().unwrap_or(Value::Null);
        Ok(Plan {
            db,
            account_id,
            unresolved_remotes: summary.get("unresolvedRemotes").and_then(|v| v.as_u64()).unwrap_or(0),
            damaged_count: summary.get("damaged").and_then(|v| v.as_u64()).unwrap_or(0),
            damaged_names: summary
                .get("damagedNames")
                .and_then(|v| v.as_array())
                .map(|v| v.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
        })
    }
}

struct Plan {
    db: Value,
    account_id: String,
    unresolved_remotes: u64,
    damaged_count: u64,
    damaged_names: Vec<String>,
}

// ── Download ─────────────────────────────────────────────────────────────────

fn write_started_meta(path: &Path, started: &Started) {
    let meta = json!({
        "preparedAt": now_ms(),
        "accountId": started.account_id,
        "startedAt": started.started_at,
        "summary": started.summary,
        "files": started.files,
    });
    let _ = write_file_atomic(path, &serde_json::to_vec(&meta).unwrap());
}

impl RisuAccountImport {
    pub async fn start_download(self: &Arc<Self>) -> Result<Value, AccountError> {
        let (abort, meta_to_write) = {
            let mut inner = self.inner.lock().await;
            if inner.cancelling {
                return Err(AccountError::new("An account import is cancelling", "ACCOUNT_IMPORT_BUSY", 409));
            }
            let state = inner.state.clone();
            if inner.job.is_none() || !(state == "ready" || state == "paused") {
                return Err(AccountError::new(&format!("Cannot start downloading while {state}"), "ACCOUNT_IMPORT_STATE", 409));
            }
            if inner.token.is_none() {
                return Err(login_expired());
            }
            let meta_to_write = if inner.started.is_none() {
                let Some(job) = inner.job.as_ref() else {
                    return Err(AccountError::new(&format!("Cannot start downloading while {state}"), "ACCOUNT_IMPORT_STATE", 409));
                };
                let next = Started {
                    account_id: job.account_id.clone(),
                    started_at: now_ms(),
                    summary: Some(job.summary.clone()),
                    files: Some(job.cold.len() as u64 + job.assets.len() as u64),
                };
                inner.started = Some(next.clone());
                self.blocking.store(true, Ordering::Release);
                Some(next)
            } else {
                None
            };
            inner.state = "downloading".to_string();
            inner.last_error = None;
            let Some(job) = inner.job.as_mut() else {
                return Err(aborted_error());
            };
            job.missing = Vec::new();
            job.phase = Some("cold".to_string());
            job.steps = Some(Steps {
                cold: Progress { done: 0, total: Some(job.cold.len() as u64), bytes: 0, phase: None },
                assets: Progress { done: 0, total: Some(job.assets.len() as u64), bytes: 0, phase: None },
                apply: None,
            });
            job.abort = CancellationToken::new();
            (job.abort.clone(), meta_to_write)
        };
        if let Some(next) = meta_to_write {
            let meta_path = self.staging.join("meta.json");
            let abort_write = abort.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if !abort_write.is_cancelled() {
                    write_started_meta(&meta_path, &next);
                }
            })
            .await;
        }
        {
            let mut inner = self.inner.lock().await;
            if abort.is_cancelled() || inner.cancelling || inner.state != "downloading" || inner.job.is_none() {
                let meta_path = self.staging.join("meta.json");
                drop(inner);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_file(meta_path);
                })
                .await;
                return Err(aborted_error());
            }
            let me = self.clone();
            let abort_run = abort.clone();
            let handle = tokio::spawn(async move {
                let worker = me.clone();
                let outcome = tokio::task::spawn_blocking(move || worker.run_download(&abort_run));
                me.finish_download(outcome).await;
            });
            if let Some(job) = inner.job.as_mut() {
                job.handle = Some(handle);
            }
        }
        Ok(json!({ "ok": true }))
    }

    async fn finish_download(self: &Arc<Self>, outcome: tokio::task::JoinHandle<Result<(), AccountError>>) {
        let result = match outcome.await {
            Ok(inner) => inner,
            Err(e) => Err(AccountError::new(&e.to_string(), "ACCOUNT_DOWNLOAD", 400)),
        };
        let me = self.clone();
        let auto_apply = match &result {
            Ok(()) => {
                let mut inner = self.inner.lock().await;
                if inner.cancelling || inner.state != "downloading" {
                    return;
                }
                inner.state = "downloaded".to_string();
                let missing = inner.job.as_ref().map(|j| j.missing.len()).unwrap_or(0);
                drop(inner);
                missing == 0
            }
            Err(error) => {
                let mut inner = self.inner.lock().await;
                if inner.cancelling || inner.state != "downloading" {
                    return;
                }
                inner.last_error = Some(ErrInfo { message: error.message.clone(), code: Some(error.code.clone()) });
                if error.code == "ACCOUNT_LOGIN_EXPIRED" {
                    inner.token = None;
                    inner.state = "needs-login".to_string();
                } else {
                    inner.state = "paused".to_string();
                }
                false
            }
        };
        if auto_apply {
            let _ = me.start_apply().await;
        }
    }

    fn run_download(&self, abort: &CancellationToken) -> Result<(), AccountError> {
        self.download_cold(abort)?;
        if abort.is_cancelled() {
            return Err(aborted_error());
        }
        // The cold items name more images and plugin values, so the number of
        // files is known only now.
        let started_snapshot = {
            let mut inner = self.inner.blocking_lock();
            let files = inner.job.as_ref().map(|j| j.cold.len() as u64 + j.assets.len() as u64);
            if let (Some(started), Some(files)) = (inner.started.as_mut(), files) {
                started.files = Some(files);
                Some(started.clone())
            } else {
                None
            }
        };
        if let Some(started) = started_snapshot {
            if abort.is_cancelled() {
                return Err(aborted_error());
            }
            write_started_meta(&self.staging.join("meta.json"), &started);
        }
        self.download_assets(abort)
    }

    fn download_cold(&self, abort: &CancellationToken) -> Result<(), AccountError> {
        let cold_dir = cold_dir(&self.staging);
        let mut queue: Vec<String> = {
            let mut inner = self.inner.blocking_lock();
            let Some(job) = inner.job.as_mut() else {
                return Err(aborted_error());
            };
            job.phase = Some("cold".to_string());
            let mut ordered = job.cold.clone();
            // Plugin storage items first: the index names the other ids.
            ordered.sort_by_key(|id| std::cmp::Reverse(job.plugin_cold.contains(id)));
            ordered
        };
        let mut seen: HashSet<String> = queue.iter().cloned().collect();
        while !queue.is_empty() {
            if abort.is_cancelled() {
                return Err(aborted_error());
            }
            let id = queue.remove(0);
            let is_plugin = {
                let inner = self.inner.blocking_lock();
                let Some(job) = inner.job.as_ref() else {
                    return Err(aborted_error());
                };
                job.plugin_cold.contains(&id)
            };
            let mut item = read_staged_cold(&cold_dir, &id);
            if !is_valid_cold_item(item.as_ref(), is_plugin) {
                if abort.is_cancelled() {
                    return Err(aborted_error());
                }
                let _ = std::fs::remove_file(cold_dir.join(&id));
                let resp = self.with_retry(
                    &format!("cold {id}"),
                    || self.read_cold(&id, abort),
                    Some(&mut |resp: &Response| {
                        item = parse_cold_item(&resp.body);
                        is_valid_cold_item(item.as_ref(), is_plugin)
                    }),
                    abort,
                )?;
                if resp.status == 403 {
                    return Err(login_expired());
                }
                if resp.status == 404 {
                    item = None;
                    self.push_missing("cold", &id, 404, "not-found");
                } else if resp.status != 200 {
                    return Err(unexpected_status(&format!("cold {id}"), resp.status));
                } else if resp.unreadable {
                    item = None;
                    self.push_missing("cold", &id, 200, "unreadable");
                } else {
                    if abort.is_cancelled() {
                        return Err(aborted_error());
                    }
                    self.ensure_disk_space(resp.body.len() as u64)?;
                    self.write_staged_prechecked(&cold_dir.join(&id), &resp.body)?;
                    let mut inner = self.inner.blocking_lock();
                    if let Some(steps) = inner.job.as_mut().and_then(|j| j.steps.as_mut()) {
                        steps.cold.bytes += resp.body.len() as u64;
                    }
                }
            }
            if let Some(item) = item.as_ref() {
                let refs = list_plugin_index_cold_keys(item);
                let character = item.get("character").cloned();
                let mut inner = self.inner.blocking_lock();
                let Some(job) = inner.job.as_mut() else {
                    return Err(AccountError::new("aborted", "ACCOUNT_ABORTED", 400));
                };
                for reference in refs {
                    if !safe_name(&reference) {
                        continue;
                    }
                    job.plugin_cold.insert(reference.clone());
                    if seen.contains(&reference) {
                        continue;
                    }
                    seen.insert(reference.clone());
                    queue.push(reference.clone());
                    job.cold.push(reference);
                }
                if let Some(character) = character {
                    let assets = list_account_asset_keys(&Value::Object(Map::from_iter([("characters".into(), json!([character]))])));
                    for key in assets {
                        if safe_name(key.strip_prefix("assets/").unwrap_or(&key)) && job.asset_set.insert(key.clone()) {
                            job.assets.push(key);
                        }
                    }
                }
            }
            // Node counts a cold item as processed whether or not it arrived —
            // a 404 still advances the plan, and `remainingSeconds` reads these.
            {
                let mut inner = self.inner.blocking_lock();
                if let Some(job) = inner.job.as_mut() {
                    if let Some(steps) = job.steps.as_mut() {
                        steps.cold.done += 1;
                        steps.cold.total = Some(steps.cold.done + queue.len() as u64);
                        steps.assets.total = Some(job.assets.len() as u64);
                    }
                }
            }
        }
        Ok(())
    }

    fn download_assets(&self, abort: &CancellationToken) -> Result<(), AccountError> {
        let assets_dir = assets_dir(&self.staging);
        let keys: Vec<String> = {
            let mut inner = self.inner.blocking_lock();
            let Some(job) = inner.job.as_mut() else {
                return Err(aborted_error());
            };
            job.phase = Some("assets".to_string());
            // Insertion order, like the node Set: the fake account expires the
            // token after N reads, so the order decides what is staged.
            let keys: Vec<String> = job.assets.clone();
            job.steps = Some(Steps {
                cold: job.steps.as_ref().map(|s| s.cold).unwrap_or(Progress { done: 0, total: Some(0), bytes: 0, phase: None }),
                assets: Progress { done: 0, total: Some(keys.len() as u64), bytes: 0, phase: None },
                apply: job.steps.as_ref().and_then(|s| s.apply),
            });
            keys
        };
        for key in &keys {
            if abort.is_cancelled() {
                return Err(aborted_error());
            }
            let name = key.strip_prefix("assets/").unwrap_or(key).to_string();
            if staged_asset_matches(&assets_dir, &name) {
                self.bump_step(|steps| steps.assets.done += 1);
                continue;
            }
            if abort.is_cancelled() {
                return Err(aborted_error());
            }
            let _ = std::fs::remove_file(assets_dir.join(&name));
            let hash = hashed_asset(&name).map(str::to_string);
            let resp = self.with_retry(
                &format!("asset {name}"),
                || self.read_key(key, false, abort),
                Some(&mut |resp: &Response| hash.as_ref().map(|h| sha256_hex(&resp.body) == *h).unwrap_or(true)),
                abort,
            )?;
            if resp.status == 403 {
                return Err(login_expired());
            }
            if resp.status == 204 {
                self.push_missing("asset", key, 204, "not-found");
            } else if resp.status != 200 {
                return Err(unexpected_status(&format!("asset {name}"), resp.status));
            } else if resp.unreadable {
                self.push_missing("asset", key, 200, "unreadable");
            } else {
                if abort.is_cancelled() {
                    return Err(aborted_error());
                }
                self.ensure_disk_space(resp.body.len() as u64)?;
                self.write_staged_prechecked(&assets_dir.join(&name), &resp.body)?;
                self.bump_step(|steps| steps.assets.bytes += resp.body.len() as u64);
            }
            self.bump_step(|steps| steps.assets.done += 1);
        }
        Ok(())
    }

    fn bump_step(&self, f: impl Fn(&mut Steps)) {
        if let Some(steps) = self.inner.blocking_lock().job.as_mut().and_then(|j| j.steps.as_mut()) {
            f(steps);
        }
    }

    fn push_missing(&self, kind: &str, key: &str, status: u16, reason: &str) {
        if let Some(job) = self.inner.blocking_lock().job.as_mut() {
            job.missing.push(json!({ "kind": kind, "key": key, "status": status, "reason": reason }));
        }
    }
}

// ── Apply ────────────────────────────────────────────────────────────────────

impl RisuAccountImport {
    pub async fn start_apply(self: &Arc<Self>) -> Result<Value, AccountError> {
        if let Some(app_state) = self.state.get() {
            if app_state.import_in_progress.load(Ordering::Acquire)
                || app_state.server_backup_in_progress.load(Ordering::Acquire)
                || app_state.inlay_compress.load(Ordering::Acquire)
                || app_state.inlay_path_change_in_progress.load(Ordering::Acquire)
            {
                return Err(AccountError::new("Another import or backup operation is already in progress", "ACCOUNT_IMPORT_BUSY", 409));
            }
        }
        {
            let mut inner = self.inner.lock().await;
            if inner.cancelling {
                return Err(AccountError::new("An account import is cancelling", "ACCOUNT_IMPORT_BUSY", 409));
            }
            let state = inner.state.clone();
            if inner.job.is_none() || state != "downloaded" {
                return Err(AccountError::new(&format!("Nothing downloaded to apply ({state})"), "ACCOUNT_IMPORT_STATE", 409));
            }
            inner.state = "applying".to_string();
            inner.last_error = None;
            let Some(job) = inner.job.as_mut() else {
                return Err(AccountError::new("aborted", "ACCOUNT_ABORTED", 400));
            };
            job.phase = Some("apply".to_string());
            if let Some(steps) = job.steps.as_mut() {
                steps.apply = Some(Progress { done: 0, total: Some(0), bytes: 0, phase: None });
            }
            let me = self.clone();
            let handle = tokio::spawn(async move {
                let worker = me.clone();
                let built = tokio::task::spawn_blocking(move || worker.build_apply_plan()).await;
                let result = match built {
                    Ok(Ok((assets, cold, database, total))) => me.apply_entries(assets, cold, database, total).await,
                    Ok(Err(err)) => Err(err),
                    Err(join_err) => Err(AccountError::new(&join_err.to_string(), "ACCOUNT_APPLY", 400)),
                };
                me.finish_apply(result).await;
            });
            job.handle = Some(handle);
        }
        Ok(json!({ "ok": true }))
    }

    /// assets, cold items, then the database (the backup import keeps the
    /// database until the stream ends).
    fn build_apply_plan(&self) -> Result<(Vec<String>, Vec<String>, PathBuf, u64), AccountError> {
        let assets_dir = assets_dir(&self.staging);
        let cold_dir = cold_dir(&self.staging);
        let (assets, cold, _missing) = {
            let inner = self.inner.blocking_lock();
            let Some(job) = inner.job.as_ref() else {
                return Err(AccountError::new("aborted", "ACCOUNT_ABORTED", 400));
            };
            let missing: HashSet<String> = job.missing.iter().filter_map(|m| Some(format!("{}:{}", m.get("kind")?.as_str()?, m.get("key")?.as_str()?))).collect();
            (
                job.assets.iter().filter(|key| !missing.contains(&format!("asset:{key}"))).cloned().collect::<Vec<_>>(),
                job.cold.iter().filter(|id| !missing.contains(&format!("cold:{id}"))).cloned().collect::<Vec<_>>(),
                job.missing.len(),
            )
        };
        let database = self.staging.join("database.risudat");
        let mut total = file_size(&database);
        for key in &assets {
            total += file_size(&assets_dir.join(key.strip_prefix("assets/").unwrap_or(key)));
        }
        for id in &cold {
            total += file_size(&cold_dir.join(id));
        }
        if let Some(steps) = self.inner.blocking_lock().job.as_mut().and_then(|j| j.steps.as_mut()) {
            steps.apply = Some(Progress { done: 0, total: Some(total), bytes: 0, phase: None });
        }
        Ok((assets, cold, database, total))
    }

    async fn apply_entries(
        self: &Arc<Self>,
        assets: Vec<String>,
        cold: Vec<String>,
        database: PathBuf,
        total_bytes: u64,
    ) -> Result<Value, AccountError> {
        struct AccountImportFlag(Arc<AppState>);
        impl Drop for AccountImportFlag {
            fn drop(&mut self) {
                self.0.import_in_progress.store(false, Ordering::Release);
            }
        }

        let state = self.state.get().unwrap().clone();
        if state.inlay_compress.load(Ordering::Acquire)
            || state.server_backup_in_progress.load(Ordering::Acquire)
            || state.inlay_path_change_in_progress.load(Ordering::Acquire)
        {
            return Err(AccountError::new("Another import or backup operation is already in progress", "ACCOUNT_IMPORT_BUSY", 409));
        }
        if state
            .import_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(AccountError::new("Another import is already in progress", "ACCOUNT_IMPORT_BUSY", 409));
        }
        let _import_flag = AccountImportFlag(state.clone());
        if state.inlay_compress.load(Ordering::Acquire)
            || state.server_backup_in_progress.load(Ordering::Acquire)
            || state.inlay_path_change_in_progress.load(Ordering::Acquire)
        {
            return Err(AccountError::new("Another import or backup operation is already in progress", "ACCOUNT_IMPORT_BUSY", 409));
        }
        let disk = backups::check_disk_space(&state.save_dir, total_bytes.saturating_mul(backups::BACKUP_DISK_HEADROOM));
        if !disk.0 {
            return Err(AccountError::new("Not enough free disk space to apply the import", "ACCOUNT_DISK_FULL", 507));
        }
        // Writes accepted before the import started may still be in flight.
        let _ = tokio::task::spawn_blocking({
            let state = state.clone();
            move || state.session_lock.when_idle(Duration::from_secs(120))
        })
        .await;

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(16);
        let assets_dir = assets_dir(&self.staging);
        let cold_dir = cold_dir(&self.staging);
        let me = Arc::clone(self);
        let producer = tokio::task::spawn_blocking(move || -> Result<(), AccountError> {
            let send_entry = |entry_name: &str, data: Vec<u8>, done_inc: u64| -> Result<bool, AccountError> {
                let raw_len = data.len() as u64;
                let frame = backups::try_encode_backup_entry(entry_name, &data)
                    .map_err(|msg| AccountError::new(&msg, "ACCOUNT_STAGING", 400))?;
                let frame_len = frame.len() as u64;
                if tx.blocking_send(Ok(bytes::Bytes::from(frame))).is_err() {
                    return Ok(false);
                }
                if let Some(apply) = me
                    .inner
                    .blocking_lock()
                    .job
                    .as_mut()
                    .and_then(|j| j.steps.as_mut())
                    .and_then(|s| s.apply.as_mut())
                {
                    apply.done += done_inc.max(raw_len);
                    apply.bytes += frame_len;
                }
                Ok(true)
            };
            let mut closed = false;
            for key in &assets {
                let name = key.strip_prefix("assets/").unwrap_or(key);
                let data = match std::fs::read(assets_dir.join(name)) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        let msg = err.to_string();
                        let _ = tx.blocking_send(Err(err));
                        return Err(AccountError::new(&msg, "ACCOUNT_STAGING", 400));
                    }
                };
                if !send_entry(name, data, 0)? {
                    closed = true;
                    break;
                }
            }
            if !closed {
                for id in &cold {
                    let data = match std::fs::read(cold_dir.join(id)) {
                        Ok(bytes) => bytes,
                        Err(err) => {
                            let msg = err.to_string();
                            let _ = tx.blocking_send(Err(err));
                            return Err(AccountError::new(&msg, "ACCOUNT_STAGING", 400));
                        }
                    };
                    if !send_entry(&format!("coldstorage/{id}"), data, 0)? {
                        closed = true;
                        break;
                    }
                }
            }
            if !closed {
                let db_bytes = match std::fs::read(&database) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        let msg = err.to_string();
                        let _ = tx.blocking_send(Err(err));
                        return Err(AccountError::new(&msg, "ACCOUNT_STAGING", 400));
                    }
                };
                let _ = send_entry("database.risudat", db_bytes, 0)?;
            }
            Ok(())
        });

        let body = axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
        let outcome = backups::import_backup_from_source(&state, body, 0).await;
        let producer_res = producer.await.ok();
        let outcome_summary = outcome.as_ref().map(|s| json!({
            "ok": true,
            "assetsRestored": s.assets_restored,
            "bytesReceived": s.bytes_received,
            "coldStorageFailed": s.cold_storage_failed,
            "pluginStorageColdFailed": s.plugin_storage_cold_failed,
        }));
        // Every page loaded before the swap holds the old data in memory.
        state.session_lock.revoke_all();
        if let Some(Err(staging_err)) = producer_res {
            return Err(staging_err);
        }
        let summary = outcome_summary.unwrap_or(Value::Null);
        outcome.map_err(|err| AccountError::new(&err.message, &err.code, err.status.as_u16()))?;
        Ok(summary)
    }

    async fn finish_apply(self: &Arc<Self>, result: Result<Value, AccountError>) {
        let mut inner = self.inner.lock().await;
        match result {
            Ok(summary) => {
                let missing = inner.job.as_ref().map(|j| j.missing.len()).unwrap_or(0);
                let mut merged = summary.as_object().cloned().unwrap_or_default();
                merged.insert("missing".into(), json!(missing));
                inner.last_result = Some(Value::Object(merged));
                inner.token = None;
                inner.job = None;
                inner.started = None;
                self.blocking.store(false, Ordering::Release);
                // Stays `applying` until the staged files are gone, so a new
                // prepare cannot stage files this cleanup would then delete.
            }
            Err(error) => {
                inner.last_error = Some(ErrInfo { message: error.message, code: Some(error.code) });
                inner.state = "downloaded".to_string();
                return;
            }
        }
        drop(inner);
        let _ = std::fs::remove_file(self.staging.join("meta.json"));
        // Stays applying until the files are gone, so a new prepare cannot
        // stage files that this cleanup would then delete.
        let cleanup = self.staging.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(cleanup)).await;
        self.inner.lock().await.state = "idle".to_string();
    }

    pub async fn cancel(self: &Arc<Self>) -> Result<Value, AccountError> {
        let (checking, job) = {
            let mut inner = self.inner.lock().await;
            if inner.state == "applying" || inner.cancelling {
                return Err(AccountError::new(
                    &format!("Cannot cancel while {}", if inner.cancelling { "cancelling" } else { inner.state.as_str() }),
                    "ACCOUNT_IMPORT_BUSY",
                    409,
                ));
            }
            let _ = std::fs::remove_file(self.staging.join("meta.json"));
            inner.started = None;
            self.blocking.store(false, Ordering::Release);
            let checking = inner.preparing.take();
            if let Some(preparing) = checking.as_ref() {
                preparing.abort.cancel();
            }
            let job = inner.job.take();
            if let Some(job) = job.as_ref() {
                job.abort.cancel();
            }
            inner.token = None;
            inner.state = "idle".to_string();
            inner.last_error = None;
            inner.last_result = None;
            inner.cancelling = true;
            (checking, job)
        };
        if let Some(preparing) = checking {
            if let Some(handle) = preparing.handle {
                let _ = handle.await;
            }
        }
        if let Some(job) = job {
            if let Some(handle) = job.handle {
                let _ = handle.await;
            }
        }
        let staging = self.staging.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(staging)).await;
        self.inner.lock().await.cancelling = false;
        Ok(json!({ "ok": true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("prust-account-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// now_ms() once added `UNIX_EPOCH.elapsed()` on top of a value that is
    /// already the epoch in milliseconds, which reported twice the time.
    #[test]
    fn now_ms_is_the_wall_clock_once() {
        let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        let now = now_ms();
        assert!(now.abs_diff(wall) < 5_000, "now_ms drifted from the clock: {now} vs {wall}");
        assert!(now.abs_diff(crate::state::now_ms() as u128) < 5_000);
    }

    #[test]
    fn staging_quota_covers_every_staged_file() {
        let dir = temp_dir("quota");
        let staging = dir.join("account_import_staging");
        std::fs::create_dir_all(staging.join("assets")).unwrap();
        let file = staging.join("assets/saved.bin");
        std::fs::File::create(&file).unwrap().set_len(MAX_STAGED_BYTES - 10).unwrap();
        // Files staged before a restart still count against the quota.
        assert!(assert_staging_limit(&staging, 10).is_ok());
        let err = assert_staging_limit(&staging, 11).unwrap_err();
        assert_eq!(err.code, "ACCOUNT_STAGING_TOO_LARGE");
        assert_eq!(err.status, 413);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/hosts", staging.join("link")).unwrap();
            assert_eq!(assert_staging_limit(&staging, 0).unwrap_err().code, "ACCOUNT_STAGING_INVALID");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn import_for(port: u16, staging: &Path) -> Arc<RisuAccountImport> {
        let base_url = format!("http://127.0.0.1:{port}");
        Arc::new(RisuAccountImport {
            inner: tokio::sync::Mutex::new(Inner {
                state: "idle".to_string(),
                token: Some("token".to_string()),
                job: None,
                preparing: None,
                cancelling: false,
                last_error: None,
                last_result: None,
                started: None,
            }),
            blocking: std::sync::atomic::AtomicBool::new(false),
            next_request_at: std::sync::atomic::AtomicU64::new(0),
            downloaded_bytes: std::sync::atomic::AtomicU64::new(0),
            origin: url_origin(&base_url),
            base_url,
            gap_ms: 0,
            staging: staging.to_path_buf(),
            save_dir: staging.to_path_buf(),
            state: std::sync::OnceLock::new(),
            http: std::sync::OnceLock::new(),
        })
    }

    /// A stand-in for sv.risuai.xyz: one canned response per connection.
    fn fake_account(headers: &'static str, chunks: usize, chunk_len: usize, chunked: bool) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // The thread keeps the listener for the life of the test process.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut head = [0u8; 4096];
                let _ = stream.read(&mut head);
                let _ = stream.write_all(headers.as_bytes());
                for _ in 0..chunks {
                    if chunked && stream.write_all(format!("{chunk_len:x}\r\n").as_bytes()).is_err() {
                        break;
                    }
                    if stream.write_all(&vec![0u8; chunk_len]).is_err() {
                        break;
                    }
                    if chunked && stream.write_all(b"\r\n").is_err() {
                        break;
                    }
                }
                if chunked {
                    let _ = stream.write_all(b"0\r\n\r\n");
                }
                let _ = stream.flush();
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
        });
        port
    }

    fn request(import: &Arc<RisuAccountImport>) -> Result<Response, AccountError> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let me = import.clone();
        let abort = CancellationToken::new();
        rt.block_on(async move {
            tokio::task::spawn_blocking(move || me.request_once("/api/account/read/x", &[], "token", &abort))
                .await
                .unwrap()
        })
    }

    #[test]
    fn oversized_response_is_refused_from_the_header() {
        let dir = temp_dir("declared");
        let port = fake_account("HTTP/1.1 200 OK\r\ncontent-length: 104857601\r\n\r\n", 0, 0, false);
        let import = import_for(port, &dir);
        let err = request(&import).unwrap_err();
        assert_eq!(err.code, "ACCOUNT_RESPONSE_TOO_LARGE");
        assert_eq!(err.status, 413);
        // Nothing was buffered: the body was refused before it was read.
        assert_eq!(import.downloaded_bytes.load(Ordering::Relaxed), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn response_that_does_not_fit_the_staged_quota_is_refused() {
        let dir = temp_dir("staged-cap");
        let port = fake_account("HTTP/1.1 200 OK\r\ncontent-length: 1048576\r\n\r\n", 1, 1024 * 1024, false);
        let import = import_for(port, &dir);
        import.downloaded_bytes.store(MAX_STAGED_BYTES - 512 * 1024, Ordering::Relaxed);
        let err = request(&import).unwrap_err();
        assert_eq!(err.code, "ACCOUNT_RESPONSE_TOO_LARGE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chunked answer announces no length, so only reading it reveals that it
    /// no longer fits the quota the import has left.
    #[test]
    fn an_unannounced_body_that_outgrows_the_quota_fails_mid_stream() {
        let dir = temp_dir("mid-stream");
        let port = fake_account("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n", 3, 1024 * 1024, true);
        let import = import_for(port, &dir);
        import.downloaded_bytes.store(MAX_STAGED_BYTES - 2 * 1024 * 1024, Ordering::Relaxed);
        let err = request(&import).unwrap_err();
        assert_eq!(err.code, "ACCOUNT_RESPONSE_TOO_LARGE");
        // Some bytes had already arrived and were counted.
        assert!(import.downloaded_bytes.load(Ordering::Relaxed) > MAX_STAGED_BYTES - 2 * 1024 * 1024);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_blocking_is_lock_free_while_inner_mutex_is_held() {
        let dir = temp_dir("lock-free-blocking");
        let import = RisuAccountImport::new(&dir);
        let _guard = import.inner.blocking_lock();
        // Contending on inner mutex must not falsely report an active import (423 Locked).
        assert!(!import.is_blocking());
        import.blocking.store(true, Ordering::Release);
        assert!(import.is_blocking());
        drop(_guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_date_ms_parses_imf_fixdate_and_rejects_invalid_dates() {
        assert_eq!(http_date_ms("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480_000));
        assert_eq!(http_date_ms("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(http_date_ms("Tue, 29 Feb 2024 12:00:00 UTC"), Some(1_709_208_000_000));
        // Invalid calendar / bounds / trailing garbage
        assert_eq!(http_date_ms("Thu, 30 Feb 2024 12:00:00 GMT"), None);
        assert_eq!(http_date_ms("Wed, 29 Feb 2023 12:00:00 GMT"), None);
        assert_eq!(http_date_ms("Wed, 21 Foo 2015 07:28:00 GMT"), None);
        assert_eq!(http_date_ms("Wed, 21 Oct 2015 24:00:00 GMT"), None);
        assert_eq!(http_date_ms("Wed, 21 Oct 2015 07:28:00 PST"), None);
        assert_eq!(parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")), Some(0));
    }

    #[test]
    fn strip_prefix_preserves_asset_names_starting_with_assets_letters() {
        let key = "assets/avatar.png";
        assert_eq!(key.strip_prefix("assets/").unwrap_or(key), "avatar.png");
        let s_key = "assets/sprite.png";
        assert_eq!(s_key.strip_prefix("assets/").unwrap_or(s_key), "sprite.png");
    }

    #[test]
    fn finish_apply_error_preserves_staging_and_downloaded_state() {
        let dir = temp_dir("finish-apply-err");
        std::fs::write(dir.join("meta.json"), b"{}").unwrap();
        let import = import_for(0, &dir);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            {
                let mut inner = import.inner.lock().await;
                inner.state = "applying".to_string();
            }
            import
                .finish_apply(Err(AccountError::new("disk full", "ACCOUNT_DISK_FULL", 507)))
                .await;
            let inner = import.inner.lock().await;
            assert_eq!(inner.state, "downloaded");
            assert_eq!(inner.last_error.as_ref().and_then(|e| e.code.as_deref()), Some("ACCOUNT_DISK_FULL"));
        });
        assert!(dir.join("meta.json").exists(), "staging must be preserved on apply error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_apply_entries_imports_staged_backup_and_cleans_up() {
        let dir = temp_dir("stream-apply");
        let save_dir = dir.join("save");
        let staging_dir = save_dir.join("account_import_staging");
        let db = Arc::new(crate::db::open_db(&save_dir).unwrap());
        let app_state = crate::state::AppState::new(db, save_dir.clone(), None);
        let import = RisuAccountImport::new(&save_dir);
        import.set_state(app_state.clone());
        // Seed staging only after construction: a staging dir with no started
        // import is an orphan and is (correctly) removed at startup.
        std::fs::create_dir_all(staging_dir.join("assets")).unwrap();
        std::fs::create_dir_all(staging_dir.join("cold")).unwrap();

        let db_val = json!({
            "characters": [],
            "modules": [],
            "characterOrder": [],
            "pluginCustomStorage": {},
        });
        let encoded_db = crate::risu_save::encode_risu_save_compressed(&db_val);
        std::fs::write(staging_dir.join("database.risudat"), &encoded_db).unwrap();
        std::fs::write(staging_dir.join("assets/avatar.png"), b"pngdata").unwrap();
        std::fs::write(staging_dir.join("meta.json"), b"{\"startedAt\":1}").unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            {
                let mut inner = import.inner.lock().await;
                inner.state = "applying".to_string();
                inner.job = Some(Job {
                    account_id: "acc-1".into(),
                    summary: json!({}),
                    assets: vec!["assets/avatar.png".into()],
                    cold: vec![],
                    plugin_cold: HashSet::new(),
                    asset_set: HashSet::from(["assets/avatar.png".into()]),
                    missing: vec![],
                    phase: Some("apply".into()),
                    steps: None,
                    handle: None,
                    abort: CancellationToken::new(),
                });
            }
            let (assets, cold, database, total) = tokio::task::spawn_blocking({
                let im = import.clone();
                move || im.build_apply_plan().unwrap()
            })
            .await
            .unwrap();
            let res = import.apply_entries(assets, cold, database, total).await.unwrap();
            assert_eq!(res["ok"], json!(true));
            import.finish_apply(Ok(res)).await;
            let inner = import.inner.lock().await;
            assert_eq!(inner.state, "idle");
        });
        assert!(!app_state.import_in_progress.load(Ordering::Relaxed));
        assert_eq!(app_state.db.kv_get("assets/avatar.png").as_deref(), Some(b"pngdata".as_slice()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_during_active_job_returns_aborted_without_panic_and_cleans_tmp() {
        let dir = temp_dir("cancel-no-panic");
        let existing_dir = dir.join("not-a-file");
        std::fs::create_dir_all(&existing_dir).unwrap();
        assert!(write_file_atomic(&existing_dir, b"abc").is_err());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.ends_with(".tmp") || name.contains(".tmp.")
            })
            .collect();
        assert!(leftovers.is_empty(), "write_file_atomic error must remove .tmp file");

        let import = import_for(0, &dir);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let abort = CancellationToken::new();
        rt.block_on(async {
            {
                let mut inner = import.inner.lock().await;
                inner.state = "downloading".to_string();
                inner.job = Some(Job {
                    account_id: "acc-abort".into(),
                    summary: json!({}),
                    assets: vec!["assets/a.png".into()],
                    cold: vec!["cold-1".into()],
                    plugin_cold: HashSet::new(),
                    asset_set: HashSet::from(["assets/a.png".into()]),
                    missing: vec![],
                    phase: Some("cold".into()),
                    steps: None,
                    handle: None,
                    abort: abort.clone(),
                });
            }
            let res = import.cancel().await.unwrap();
            assert_eq!(res["ok"], json!(true));
            assert!(abort.is_cancelled());
        });
        assert_eq!(import.download_cold(&abort).unwrap_err().code, "ACCOUNT_ABORTED");
        assert_eq!(import.download_assets(&abort).unwrap_err().code, "ACCOUNT_ABORTED");
        assert_eq!(import.build_apply_plan().unwrap_err().code, "ACCOUNT_ABORTED");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_prepare_redacts_token_and_request_once_aborts_cleanly() {
        let dir = temp_dir("redact-abort");
        let import = import_for(0, &dir);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let secret = "tok_secret_value_999";
        rt.block_on(async {
            {
                let mut inner = import.inner.lock().await;
                inner.state = "preparing".to_string();
                inner.token = Some(secret.to_string());
            }
            let handle = tokio::task::spawn_blocking(move || -> Result<(Job, Value), AccountError> {
                Err(AccountError::new(&format!("boom with {secret}"), "ACCOUNT_REQUEST_FAILED", 424))
            });
            import.finish_prepare(CancellationToken::new(), handle, secret.to_string()).await;
            let status = import.status().await;
            let err_msg = status["error"]["message"].as_str().unwrap_or("");
            assert!(!err_msg.contains(secret), "token leaked into status error: {err_msg}");
            assert!(err_msg.contains("<token>"), "{err_msg}");
        });

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n");
                let _ = s.flush();
                std::thread::sleep(Duration::from_secs(5));
            }
        });
        let slow_import = import_for(port, &dir);
        let abort = CancellationToken::new();
        let abort_trigger = abort.clone();
        rt.block_on(async move {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                abort_trigger.cancel();
            });
            let started = std::time::Instant::now();
            let err = tokio::task::spawn_blocking(move || slow_import.request_once("/api/account/read/x", &[], "token", &abort))
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(err.code, "ACCOUNT_ABORTED");
            assert!(started.elapsed() < Duration::from_secs(2));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_entries_rejects_409_when_backup_or_inlay_compress_active() {
        let dir = temp_dir("apply-409");
        let save_dir = dir.join("save");
        let db = Arc::new(crate::db::open_db(&save_dir).unwrap());
        let app_state = crate::state::AppState::new(db, save_dir.clone(), None);
        let import = RisuAccountImport::new(&save_dir);
        import.set_state(app_state.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            app_state.server_backup_in_progress.store(true, Ordering::Release);
            let err1 = import.apply_entries(vec![], vec![], save_dir.join("db"), 0).await.unwrap_err();
            assert_eq!(err1.status, 409);
            app_state.server_backup_in_progress.store(false, Ordering::Release);

            app_state.inlay_compress.store(true, Ordering::Release);
            let err2 = import.apply_entries(vec![], vec![], save_dir.join("db"), 0).await.unwrap_err();
            assert_eq!(err2.status, 409);
            app_state.inlay_compress.store(false, Ordering::Release);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
