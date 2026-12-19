use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use url::Url;
use uuid::Uuid;

pub const DEFAULT_BACKEND_URL: &str = "http://127.0.0.1:6001";
pub const ENV_BACKEND_URL: &str = "POCKETRISU_BACKEND_URL";
pub const ENV_BACKEND_CA_CERT: &str = "POCKETRISU_BACKEND_CA_CERT";
pub const ENV_CONFIG_DIR: &str = "POCKETRISU_DESKTOP_CONFIG_DIR";
pub const ENV_WEBVIEW_DATA_DIR: &str = "POCKETRISU_DESKTOP_WEBVIEW_DATA_DIR";
pub const ENV_BRIDGE_PORT: &str = "POCKETRISU_DESKTOP_BRIDGE_PORT";
pub const ENV_BRIDGE_ADDR_FILE: &str = "POCKETRISU_DESKTOP_BRIDGE_ADDR_FILE";

const CONFIG_FILENAME: &str = "backend.json";
const MAX_BACKEND_URL_LEN: usize = 2048;

/// Stable non-privileged loopback port band (`18000..29999`) below Linux/Android
/// `ip_local_port_range` (`32768..60999`) and IANA/Windows ephemeral ports (`49152..65535`).
pub const STABLE_ORIGIN_PORT_BASE: u16 = 18_000;
pub const STABLE_ORIGIN_PORT_SPAN: u16 = 12_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackendConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub backend_ports: BTreeMap<String, u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookie_salt: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    Env,
    Saved,
    Default,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedBackendConfig {
    pub backend_url: String,
    pub source: ConfigSource,
    pub env_override: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_override_error: Option<String>,
    pub saved_url: Option<String>,
    pub backend_ports: BTreeMap<String, u16>,
}

/// Validates and normalizes a self-hosted PocketRisu backend base URL.
///
/// Accepts `http://` and `https://` URLs with a valid host, optional port, and optional
/// base path (trailing slashes stripped). Rejects embedded credentials, query strings,
/// and URL fragments.
pub fn validate_and_normalize_backend_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Backend URL cannot be empty.".to_string());
    }
    if trimmed.len() > MAX_BACKEND_URL_LEN {
        return Err(format!(
            "Backend URL exceeds maximum length ({MAX_BACKEND_URL_LEN} bytes)."
        ));
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("Backend URL must not contain control characters.".to_string());
    }

    let parsed =
        Url::parse(trimmed).map_err(|err| format!("Invalid backend URL '{trimmed}': {err}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "Unsupported URL scheme '{other}'. Use http:// or https://."
            ));
        }
    }

    if parsed.host_str().is_none() {
        return Err("Backend URL must include a hostname or IP address.".to_string());
    }

    if parsed.port() == Some(0) {
        return Err("Backend URL port must not be 0.".to_string());
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Backend URL must not include embedded credentials.".to_string());
    }

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("Backend URL must not include a query string or fragment.".to_string());
    }

    let mut normalized = parsed.to_string();
    while normalized.ends_with('/') {
        normalized.pop();
    }

    Ok(normalized)
}

/// Stable 64-bit FNV-1a hash used to derive deterministic per-backend origin ports.
fn fnv1a_64(input: &str) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET_BASIS;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Returns the deterministic preferred loopback port for a normalized backend URL.
pub fn deterministic_port_for_backend(normalized_backend_url: &str) -> u16 {
    let offset = (fnv1a_64(normalized_backend_url) % u64::from(STABLE_ORIGIN_PORT_SPAN)) as u16;
    STABLE_ORIGIN_PORT_BASE + offset
}

/// Returns the deterministic per-backend cookie name prefix (`__pr_<64hex>_`).
///
/// RFC 6265 scopes browser cookies by host rather than port, so prefixing cookies per backend
/// guarantees session cookies from one self-hosted server can never be forwarded to another.
pub fn backend_cookie_prefix(normalized_backend_url: &str) -> String {
    let digest = Sha256::digest(normalized_backend_url.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("__pr_{hex}_")
}

/// Returns a per-installation salted per-backend cookie name prefix (`__pr_<64hex>_`).
///
/// Computing `SHA-256(cookie_salt || 0x00 || normalized_backend_url)` prevents predictable
/// fixed-prefix collisions across installations while keeping cookies isolated per backend.
pub fn backend_cookie_prefix_with_salt(cookie_salt: &str, normalized_backend_url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(cookie_salt.as_bytes());
    hasher.update([0u8]);
    hasher.update(normalized_backend_url.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("__pr_{hex}_")
}

fn is_valid_cookie_salt(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Loads or initializes the per-installation 256-bit (64-hex) cookie salt persisted in `backend.json`.
pub fn ensure_cookie_salt(config_dir: &Path) -> Result<String, String> {
    let mut cfg = load_saved_config(config_dir).unwrap_or_default();
    if let Some(salt) = cfg.cookie_salt.as_deref().filter(|s| is_valid_cookie_salt(s)) {
        return Ok(salt.to_string());
    }
    let salt = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    cfg.cookie_salt = Some(salt.clone());
    write_config_file(config_dir, &cfg)?;
    Ok(salt)
}

pub fn config_file_path(config_dir: &Path) -> PathBuf {
    config_dir.join(CONFIG_FILENAME)
}

pub fn load_saved_config(config_dir: &Path) -> Option<BackendConfig> {
    let path = config_file_path(config_dir);
    let raw = fs::read_to_string(path).ok()?;
    let parsed: BackendConfig = serde_json::from_str(&raw).ok()?;
    let backend_url = parsed
        .backend_url
        .as_deref()
        .and_then(|u| validate_and_normalize_backend_url(u).ok());
    let mut normalized_ports = BTreeMap::new();
    let mut seen_ports = HashSet::new();
    for (url_key, port) in parsed.backend_ports {
        if port >= 1024 {
            if let Ok(clean_key) = validate_and_normalize_backend_url(&url_key) {
                if !normalized_ports.contains_key(&clean_key) && seen_ports.insert(port) {
                    normalized_ports.insert(clean_key, port);
                }
            }
        }
    }
    let cookie_salt = parsed.cookie_salt.filter(|s| is_valid_cookie_salt(s));
    if backend_url.is_none() && normalized_ports.is_empty() && cookie_salt.is_none() {
        return None;
    }
    Some(BackendConfig {
        backend_url,
        backend_ports: normalized_ports,
        cookie_salt,
    })
}

fn write_config_file(config_dir: &Path, cfg: &BackendConfig) -> Result<(), String> {
    let mut dirs = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dirs.mode(0o700);
    }
    dirs.recursive(true).create(config_dir).map_err(|err| {
        format!(
            "Failed to create config directory '{}': {err}",
            config_dir.display()
        )
    })?;
    let serialized = serde_json::to_string_pretty(cfg)
        .map_err(|err| format!("Failed to serialize backend config: {err}"))?;
    let content = format!("{serialized}\n");

    let path = config_file_path(config_dir);
    let tmp_path = config_dir.join(format!(
        "{CONFIG_FILENAME}.tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to write temporary backend config '{}': {err}",
            tmp_path.display()
        ));
    }

    if let Err(err) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to atomically replace backend config '{}': {err}",
            path.display()
        ));
    }

    Ok(())
}

pub fn save_config(config_dir: &Path, backend_url: &str) -> Result<String, String> {
    let normalized = validate_and_normalize_backend_url(backend_url)?;
    let mut cfg = load_saved_config(config_dir).unwrap_or_default();
    cfg.backend_url = Some(normalized.clone());
    write_config_file(config_dir, &cfg)?;
    Ok(normalized)
}

/// Atomically persists the active `backend_url` and (optionally) its reserved loopback port in a
/// single `backend.json` write, failing before touching disk if the port is owned by another URL.
pub fn save_config_and_port(
    config_dir: &Path,
    backend_url: &str,
    port: Option<u16>,
) -> Result<String, String> {
    let normalized = validate_and_normalize_backend_url(backend_url)?;
    let mut cfg = load_saved_config(config_dir).unwrap_or_default();

    if let Some(p) = port {
        if let Some((owner, _)) = cfg
            .backend_ports
            .iter()
            .find(|(k, &existing_p)| existing_p == p && *k != &normalized)
        {
            return Err(format!(
                "Loopback port {p} is already reserved by backend '{owner}'."
            ));
        }
        cfg.backend_ports.insert(normalized.clone(), p);
    }

    cfg.backend_url = Some(normalized.clone());
    write_config_file(config_dir, &cfg)?;
    Ok(normalized)
}

/// Atomically clears the saved default backend URL while optionally persisting the fallback
/// backend's reserved loopback port in the same write.
pub fn clear_saved_config_and_persist_port(
    config_dir: &Path,
    fallback_backend_url: &str,
    port: Option<u16>,
) -> Result<(), String> {
    let mut cfg = load_saved_config(config_dir).unwrap_or_default();
    cfg.backend_url = None;

    if let Some(p) = port {
        let normalized_fallback = validate_and_normalize_backend_url(fallback_backend_url)?;
        if let Some((owner, _)) = cfg
            .backend_ports
            .iter()
            .find(|(k, &existing_p)| existing_p == p && *k != &normalized_fallback)
        {
            return Err(format!(
                "Loopback port {p} is already reserved by backend '{owner}'."
            ));
        }
        cfg.backend_ports.insert(normalized_fallback, p);
    }

    if !cfg.backend_ports.is_empty() || cfg.cookie_salt.is_some() {
        return write_config_file(config_dir, &cfg);
    }

    let path = config_file_path(config_dir);
    if !path.exists() {
        return Ok(());
    }
    fs::remove_file(&path).map_err(|err| {
        format!(
            "Failed to remove backend config '{}': {err}",
            path.display()
        )
    })
}

/// Persists a backend's stable loopback port without altering the saved active `backend_url`.
/// Refuses to assign a port already persisted for a different backend URL.
pub fn persist_backend_port(config_dir: &Path, backend_url: &str, port: u16) -> Result<(), String> {
    let normalized = validate_and_normalize_backend_url(backend_url)?;
    let mut cfg = load_saved_config(config_dir).unwrap_or_default();

    if let Some((owner, _)) = cfg
        .backend_ports
        .iter()
        .find(|(k, &p)| p == port && *k != &normalized)
    {
        return Err(format!(
            "Loopback port {port} is already reserved by backend '{owner}'."
        ));
    }

    if cfg.backend_ports.get(&normalized).copied() == Some(port) {
        return Ok(());
    }
    cfg.backend_ports.insert(normalized, port);
    write_config_file(config_dir, &cfg)
}

/// Clears the saved default backend URL while preserving `backend_ports` so previously assigned
/// WebView origins remain reserved and distinct across backends.
pub fn remove_saved_config(config_dir: &Path) -> Result<(), String> {
    let path = config_file_path(config_dir);
    if !path.exists() {
        return Ok(());
    }
    if let Some(mut cfg) = load_saved_config(config_dir) {
        cfg.backend_url = None;
        if !cfg.backend_ports.is_empty() || cfg.cookie_salt.is_some() {
            return write_config_file(config_dir, &cfg);
        }
    }
    fs::remove_file(&path).map_err(|err| {
        format!(
            "Failed to remove backend config '{}': {err}",
            path.display()
        )
    })
}

pub fn resolve_backend_config(
    config_dir: &Path,
    env_override_raw: Option<&str>,
) -> ResolvedBackendConfig {
    let saved = load_saved_config(config_dir);
    let saved_url = saved.as_ref().and_then(|c| c.backend_url.clone());
    let backend_ports = saved.map(|c| c.backend_ports).unwrap_or_default();
    let (env_override, env_override_error) = match env_override_raw.map(str::trim) {
        Some(raw) if !raw.is_empty() => match validate_and_normalize_backend_url(raw) {
            Ok(url) => (Some(url), None),
            Err(err) => (
                None,
                Some(format!("Ignored invalid {ENV_BACKEND_URL}: {err}")),
            ),
        },
        _ => (None, None),
    };

    if let Some(ref url) = env_override {
        return ResolvedBackendConfig {
            backend_url: url.clone(),
            source: ConfigSource::Env,
            env_override,
            env_override_error: None,
            saved_url,
            backend_ports,
        };
    }

    if let Some(ref url) = saved_url {
        return ResolvedBackendConfig {
            backend_url: url.clone(),
            source: ConfigSource::Saved,
            env_override: None,
            env_override_error,
            saved_url,
            backend_ports,
        };
    }

    ResolvedBackendConfig {
        backend_url: DEFAULT_BACKEND_URL.to_string(),
        source: ConfigSource::Default,
        env_override: None,
        env_override_error,
        saved_url: None,
        backend_ports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_valid_urls() {
        assert_eq!(
            validate_and_normalize_backend_url(" http://127.0.0.1:6001/ ").unwrap(),
            "http://127.0.0.1:6001"
        );
        assert_eq!(
            validate_and_normalize_backend_url("https://risu.example.com/subpath///").unwrap(),
            "https://risu.example.com/subpath"
        );
    }

    #[test]
    fn rejects_invalid_urls() {
        assert!(validate_and_normalize_backend_url("").is_err());
        assert!(validate_and_normalize_backend_url("ftp://127.0.0.1:6001").is_err());
        assert!(validate_and_normalize_backend_url("http://user:pass@127.0.0.1:6001").is_err());
        assert!(validate_and_normalize_backend_url("http://127.0.0.1:6001?foo=bar").is_err());
        assert!(validate_and_normalize_backend_url("http://127.0.0.1:6001#frag").is_err());
        assert!(validate_and_normalize_backend_url("not-a-url").is_err());
        assert!(validate_and_normalize_backend_url("http://127.0.0.1:6001/\r\nbad").is_err());
        assert!(validate_and_normalize_backend_url("http://127.0.0.1:6001/\tbad").is_err());
        assert!(validate_and_normalize_backend_url("http://127.0.0.1:0").is_err());
        let too_long = format!("https://example.com/{}", "a".repeat(MAX_BACKEND_URL_LEN));
        assert!(validate_and_normalize_backend_url(&too_long).is_err());
    }

    #[test]
    fn derives_stable_distinct_ports_and_cookie_prefixes() {
        let a = "http://127.0.0.1:6001";
        let b = "http://127.0.0.1:6002";

        let port_a = deterministic_port_for_backend(a);
        let port_b = deterministic_port_for_backend(b);
        assert_eq!(port_a, deterministic_port_for_backend(a));
        assert!(port_a >= STABLE_ORIGIN_PORT_BASE);
        assert!(port_a < STABLE_ORIGIN_PORT_BASE + STABLE_ORIGIN_PORT_SPAN);
        assert_ne!(port_a, port_b);

        let prefix_a = backend_cookie_prefix(a);
        let prefix_b = backend_cookie_prefix(b);
        assert_eq!(prefix_a, backend_cookie_prefix(a));
        assert!(prefix_a.starts_with("__pr_"));
        assert!(prefix_a.ends_with('_'));
        assert_eq!(prefix_a.len(), 70);
        assert_ne!(prefix_a, prefix_b);
    }

    #[test]
    fn resolves_env_saved_default_precedence_and_preserves_distinct_port_map() {
        let dir = tempfile::tempdir().unwrap();

        let default_res = resolve_backend_config(dir.path(), None);
        assert_eq!(default_res.source, ConfigSource::Default);
        assert_eq!(default_res.backend_url, DEFAULT_BACKEND_URL);

        // Persisting a port before any saved backend_url must keep ConfigSource::Default
        persist_backend_port(dir.path(), "http://127.0.0.1:6123", 35123).unwrap();
        let still_default = resolve_backend_config(dir.path(), None);
        assert_eq!(still_default.source, ConfigSource::Default);
        assert_eq!(
            still_default
                .backend_ports
                .get("http://127.0.0.1:6123")
                .copied(),
            Some(35123)
        );

        // Persisting the same port for a different backend must be rejected
        assert!(persist_backend_port(dir.path(), "http://127.0.0.1:6124", 35123).is_err());

        save_config(dir.path(), "http://127.0.0.1:6124/").unwrap();
        persist_backend_port(dir.path(), "http://127.0.0.1:6124", 35124).unwrap();

        let saved_res = resolve_backend_config(dir.path(), None);
        assert_eq!(saved_res.source, ConfigSource::Saved);
        assert_eq!(saved_res.backend_url, "http://127.0.0.1:6124");
        assert_eq!(
            saved_res
                .backend_ports
                .get("http://127.0.0.1:6123")
                .copied(),
            Some(35123)
        );
        assert_eq!(
            saved_res
                .backend_ports
                .get("http://127.0.0.1:6124")
                .copied(),
            Some(35124)
        );

        let env_res = resolve_backend_config(dir.path(), Some("http://127.0.0.1:6999/"));
        assert_eq!(env_res.source, ConfigSource::Env);
        assert_eq!(env_res.backend_url, "http://127.0.0.1:6999");
        assert_eq!(env_res.saved_url.as_deref(), Some("http://127.0.0.1:6124"));

        // Reset clears saved backend_url while preserving backend_ports reservations
        remove_saved_config(dir.path()).unwrap();
        let after_reset = resolve_backend_config(dir.path(), None);
        assert_eq!(after_reset.source, ConfigSource::Default);
        assert_eq!(
            after_reset
                .backend_ports
                .get("http://127.0.0.1:6123")
                .copied(),
            Some(35123)
        );
    }

    #[test]
    fn reports_invalid_env_override_without_failing() {
        let dir = tempfile::tempdir().unwrap();
        let res = resolve_backend_config(dir.path(), Some("ftp://invalid-env:6001"));
        assert_eq!(res.source, ConfigSource::Default);
        assert_eq!(res.backend_url, DEFAULT_BACKEND_URL);
        assert!(res.env_override.is_none());
        assert!(res
            .env_override_error
            .as_deref()
            .unwrap_or("")
            .contains(ENV_BACKEND_URL));
    }

    #[test]
    fn deduplicates_ports_when_loading_corrupt_config() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            config_file_path(dir.path()),
            r#"{
  "backendUrl": "http://127.0.0.1:6001",
  "backendPorts": {
    "http://127.0.0.1:6001": 35001,
    "http://127.0.0.1:6002": 35001,
    "http://127.0.0.1:6003": 35003
  }
}"#,
        )
        .unwrap();

        let loaded = load_saved_config(dir.path()).unwrap();
        assert_eq!(loaded.backend_ports.len(), 2);
        assert_eq!(
            loaded.backend_ports.get("http://127.0.0.1:6001").copied(),
            Some(35001)
        );
        assert_eq!(
            loaded.backend_ports.get("http://127.0.0.1:6003").copied(),
            Some(35003)
        );
    }

    #[test]
    fn save_config_and_port_rejects_port_conflict_atomically() {
        let dir = tempfile::tempdir().unwrap();
        save_config_and_port(dir.path(), "http://127.0.0.1:6001", Some(36001)).unwrap();

        let err =
            save_config_and_port(dir.path(), "http://127.0.0.1:6002", Some(36001)).unwrap_err();
        assert!(err.contains("already reserved"));

        let saved = load_saved_config(dir.path()).unwrap();
        assert_eq!(saved.backend_url.as_deref(), Some("http://127.0.0.1:6001"));
        assert!(!saved.backend_ports.contains_key("http://127.0.0.1:6002"));

        // No temporary files may remain in config_dir
        let files: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(files, vec!["backend.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn saving_config_preserves_existing_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        save_config(dir.path(), "http://127.0.0.1:6001").unwrap();

        assert_eq!(
            fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(config_file_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let new_dir = dir.path().join("new");
        save_config(&new_dir, "http://127.0.0.1:6001").unwrap();
        assert_eq!(
            fs::metadata(new_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn ensures_and_preserves_per_installation_cookie_salt() {
        let dir = tempfile::tempdir().unwrap();
        let salt = ensure_cookie_salt(dir.path()).unwrap();
        assert_eq!(salt.len(), 64);
        assert!(salt.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(ensure_cookie_salt(dir.path()).unwrap(), salt);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(config_file_path(dir.path()))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // All config mutation helpers preserve cookie_salt
        save_config(dir.path(), "http://127.0.0.1:6001").unwrap();
        assert_eq!(
            load_saved_config(dir.path()).unwrap().cookie_salt.as_deref(),
            Some(salt.as_str())
        );

        persist_backend_port(dir.path(), "http://127.0.0.1:6001", 35001).unwrap();
        assert_eq!(
            load_saved_config(dir.path()).unwrap().cookie_salt.as_deref(),
            Some(salt.as_str())
        );

        save_config_and_port(dir.path(), "http://127.0.0.1:6002", Some(35002)).unwrap();
        assert_eq!(
            load_saved_config(dir.path()).unwrap().cookie_salt.as_deref(),
            Some(salt.as_str())
        );

        clear_saved_config_and_persist_port(dir.path(), "http://127.0.0.1:6001", Some(35001))
            .unwrap();
        assert_eq!(
            load_saved_config(dir.path()).unwrap().cookie_salt.as_deref(),
            Some(salt.as_str())
        );

        remove_saved_config(dir.path()).unwrap();
        let after_remove = load_saved_config(dir.path()).unwrap();
        assert!(after_remove.backend_url.is_none());
        assert_eq!(after_remove.cookie_salt.as_deref(), Some(salt.as_str()));

        // Salted prefixes differ across salts and across URLs
        let other_salt = "a".repeat(64);
        let p1 = backend_cookie_prefix_with_salt(&salt, "http://127.0.0.1:6001");
        let p2 = backend_cookie_prefix_with_salt(&other_salt, "http://127.0.0.1:6001");
        let p3 = backend_cookie_prefix_with_salt(&salt, "http://127.0.0.1:6002");
        assert!(p1.starts_with("__pr_"));
        assert!(p1.ends_with('_'));
        assert_eq!(p1.len(), 70);
        assert_ne!(p1, p2);
        assert_ne!(p1, p3);
        assert_ne!(p1, backend_cookie_prefix("http://127.0.0.1:6001"));
    }

    #[test]
    fn replaces_invalid_cookie_salt_while_preserving_valid_fields() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            config_file_path(dir.path()),
            r#"{
  "backendUrl": "http://127.0.0.1:6001",
  "cookieSalt": "too-short"
}"#,
        )
        .unwrap();

        let loaded = load_saved_config(dir.path()).unwrap();
        assert!(loaded.cookie_salt.is_none());
        let regenerated = ensure_cookie_salt(dir.path()).unwrap();
        assert_eq!(regenerated.len(), 64);
        let reloaded = load_saved_config(dir.path()).unwrap();
        assert_eq!(reloaded.backend_url.as_deref(), Some("http://127.0.0.1:6001"));
        assert_eq!(reloaded.cookie_salt.as_deref(), Some(regenerated.as_str()));
    }
}
