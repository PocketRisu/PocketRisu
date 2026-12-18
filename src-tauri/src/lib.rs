pub mod bridge;
pub mod config;
pub mod probe;
pub mod setup_page;

use std::path::{Path, PathBuf};

#[cfg(feature = "desktop-shell")]
use crate::bridge::{start_bridge, AssetSource, BridgeHandle, BridgeOptions};
#[cfg(all(feature = "desktop-shell", desktop))]
use crate::config::ENV_WEBVIEW_DATA_DIR;
#[cfg(feature = "desktop-shell")]
use crate::config::{ENV_BACKEND_URL, ENV_BRIDGE_ADDR_FILE, ENV_BRIDGE_PORT, ENV_CONFIG_DIR};
#[cfg(feature = "desktop-shell")]
use std::sync::Mutex;
#[cfg(all(feature = "desktop-shell", desktop))]
use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
#[cfg(all(feature = "desktop-shell", desktop))]
use tauri::webview::{DownloadEvent, NewWindowResponse};
#[cfg(all(feature = "desktop-shell", desktop))]
use tauri::WindowEvent;
#[cfg(feature = "desktop-shell")]
use tauri::{Manager, Url, WebviewUrl, WebviewWindowBuilder};

#[cfg(all(feature = "desktop-shell", desktop))]
const MENU_OPEN_APP: &str = "desktop_open_app";
#[cfg(all(feature = "desktop-shell", desktop))]
const MENU_BACKEND_SETUP: &str = "desktop_backend_setup";
#[cfg(all(feature = "desktop-shell", desktop))]
const MENU_RELOAD: &str = "desktop_reload";

#[cfg(feature = "desktop-shell")]
struct DesktopBridgeState {
    #[allow(dead_code)]
    handle: Mutex<BridgeHandle>,
}

#[cfg(feature = "desktop-shell")]
fn resolve_config_dir(app: &tauri::App) -> Result<PathBuf, String> {
    if let Ok(override_dir) = std::env::var(ENV_CONFIG_DIR) {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    app.path()
        .app_config_dir()
        .map_err(|err| format!("Failed to resolve Tauri app config directory: {err}"))
}

#[cfg(feature = "desktop-shell")]
fn resolve_fixed_bridge_port() -> Option<u16> {
    std::env::var(ENV_BRIDGE_PORT)
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
}

#[cfg(feature = "desktop-shell")]
fn resolve_addr_file() -> Option<PathBuf> {
    std::env::var(ENV_BRIDGE_ADDR_FILE)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(all(feature = "desktop-shell", desktop))]
fn build_desktop_menu(app: &tauri::App) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    let open_app = MenuItemBuilder::with_id(MENU_OPEN_APP, "Open PocketRisu").build(app)?;
    let backend_setup =
        MenuItemBuilder::with_id(MENU_BACKEND_SETUP, "Backend Settings…").build(app)?;
    let reload = MenuItemBuilder::with_id(MENU_RELOAD, "Reload").build(app)?;
    let quit = PredefinedMenuItem::quit(app, Some("Quit"))?;

    let app_submenu = SubmenuBuilder::new(app, "PocketRisu")
        .item(&open_app)
        .item(&backend_setup)
        .separator()
        .item(&reload)
        .separator()
        .item(&quit)
        .build()?;

    let edit_submenu = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;

    MenuBuilder::new(app)
        .item(&app_submenu)
        .item(&edit_submenu)
        .build()
}

#[cfg(all(feature = "desktop-shell", desktop))]
fn navigate_main_window(app: &tauri::AppHandle, target_url: String) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let target_json = serde_json::to_string(&target_url).unwrap_or_else(|_| "\"/\"".to_string());
    // Perform navigation synchronously in JS right after setting the bypass flag to avoid racing
    // WebView2's beforeunload prompt with a separate native navigate() call.
    let script = format!(
        "globalThis.__POCKETRISU_DESKTOP_NAVIGATING__ = true; window.location.assign({target_json});"
    );
    if window.eval(&script).is_err() {
        if let Ok(url) = Url::parse(&target_url) {
            let _ = window.navigate(url);
        }
    }
}

const MAX_EXTERNAL_URL_LEN: usize = 4096;
const MAX_DOWNLOAD_FILENAME_BYTES: usize = 180;
const MAX_PRESERVED_EXT_BYTES: usize = 32;

fn allowed_bridge_port(origin_str: &str) -> Option<u16> {
    let parsed = url::Url::parse(origin_str).ok()?;
    if parsed.scheme() != "http" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    match parsed.host_str() {
        Some(h) if h.eq_ignore_ascii_case("127.0.0.1") || h.eq_ignore_ascii_case("localhost") => {
            parsed.port_or_known_default()
        }
        _ => None,
    }
}

fn is_loopback_bridge_url(parsed: &url::Url, allowed_ports: &[u16]) -> bool {
    if parsed.scheme() != "http" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let host_ok = parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("127.0.0.1") || h.eq_ignore_ascii_case("localhost"));
    if !host_ok {
        return false;
    }
    parsed
        .port_or_known_default()
        .is_some_and(|port| allowed_ports.contains(&port))
}

pub fn is_allowed_webview_navigation(
    url: &url::Url,
    control_origin: &str,
    active_origin: &str,
) -> bool {
    if url.scheme() == "about" {
        return matches!(url.path(), "blank" | "srcdoc") && url.query().is_none();
    }
    let mut allowed_ports = Vec::with_capacity(2);
    if let Some(p) = allowed_bridge_port(control_origin) {
        allowed_ports.push(p);
    }
    if let Some(p) = allowed_bridge_port(active_origin) {
        if !allowed_ports.contains(&p) {
            allowed_ports.push(p);
        }
    }
    if allowed_ports.is_empty() {
        return false;
    }
    if url.scheme() == "blob" {
        return url::Url::parse(url.path())
            .ok()
            .is_some_and(|inner| is_loopback_bridge_url(&inner, &allowed_ports));
    }
    is_loopback_bridge_url(url, &allowed_ports)
}

pub fn is_allowed_external_url(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_EXTERNAL_URL_LEN {
        return false;
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    if raw
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '\\' | '"' | '\'' | '`'))
    {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.as_str().len() > MAX_EXTERNAL_URL_LEN {
        return false;
    }
    match parsed.scheme() {
        "http" | "https" => {
            parsed.host_str().is_some_and(|h| !h.is_empty())
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.port() != Some(0)
        }
        "mailto" => {
            let has_double_slash = raw.len() >= 9 && raw[..9].eq_ignore_ascii_case("mailto://");
            let path = parsed.path().trim();
            !has_double_slash && !path.is_empty() && path.contains('@')
        }
        _ => false,
    }
}

#[cfg(all(feature = "desktop-shell", desktop))]
fn open_external_url(url: &Url) {
    let raw = url.as_str();
    if !is_allowed_external_url(raw) {
        return;
    }
    if !(raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("mailto:")) {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(raw).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(raw).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", raw])
            .spawn();
    }
}

fn is_windows_reserved_stem(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && matches!(upper.as_bytes()[3], b'1'..=b'9'))
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn bound_download_filename(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some(dot_idx) = name.rfind('.') {
        if dot_idx > 0 {
            let stem = &name[..dot_idx];
            let ext = &name[dot_idx..];
            if ext.len() <= MAX_PRESERVED_EXT_BYTES && ext.len() < max_bytes {
                let mut truncated_stem =
                    truncate_utf8_bytes(stem, max_bytes - ext.len()).trim_end_matches(['.', ' ']);
                if truncated_stem.is_empty() || truncated_stem == "." || truncated_stem == ".." {
                    truncated_stem = "download";
                }
                return format!("{truncated_stem}{ext}");
            }
        }
    }
    let truncated = truncate_utf8_bytes(name, max_bytes).trim_end_matches(['.', ' ']);
    if truncated.is_empty() || truncated == "." || truncated == ".." {
        "download.bin".to_string()
    } else {
        truncated.to_string()
    }
}

pub(crate) fn sanitize_download_filename(desired_name: &str) -> String {
    let leaf = desired_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(desired_name);
    let mut sanitized: String = leaf
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    while sanitized.ends_with(['.', ' ']) {
        sanitized.pop();
    }
    let trimmed = sanitized.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "download.bin".to_string();
    }
    let bounded = bound_download_filename(trimmed, MAX_DOWNLOAD_FILENAME_BYTES);
    let stem = bounded.split('.').next().unwrap_or(&bounded);
    if is_windows_reserved_stem(stem) {
        let reserved_bounded =
            bound_download_filename(&bounded, MAX_DOWNLOAD_FILENAME_BYTES.saturating_sub(1));
        return format!("_{reserved_bounded}");
    }
    bounded
}

fn unique_download_path_with_limit(
    dir: &Path,
    desired_name: &str,
    max_numbered_suffixes: usize,
) -> PathBuf {
    let raw_name = sanitize_download_filename(desired_name);
    let initial = dir.join(&raw_name);
    if !initial.exists() {
        return initial;
    }
    let stem = Path::new(&raw_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("download");
    let ext = Path::new(&raw_name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty());
    for idx in 1..max_numbered_suffixes {
        let candidate_name = match ext {
            Some(ext) => format!("{stem} ({idx}).{ext}"),
            None => format!("{stem} ({idx})"),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let fallback_name = match ext {
        Some(ext) => format!("{stem}-{suffix}.{ext}"),
        None => format!("{stem}-{suffix}"),
    };
    dir.join(fallback_name)
}

pub fn unique_download_path(dir: &Path, desired_name: &str) -> PathBuf {
    unique_download_path_with_limit(dir, desired_name, 10_000)
}

#[cfg(feature = "desktop-shell")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default().setup(|app| {
        let config_dir = resolve_config_dir(app).map_err(std::io::Error::other)?;
        let env_backend_url = std::env::var(ENV_BACKEND_URL)
            .ok()
            .filter(|v| !v.trim().is_empty());

        let asset_source = if tauri::is_dev() {
            let dev_url = app
                .config()
                .build
                .dev_url
                .as_ref()
                .map(|u| u.to_string().trim_end_matches('/').to_string())
                .unwrap_or_else(|| "http://127.0.0.1:5174".to_string());
            AssetSource::ViteDevProxy { dev_url }
        } else {
            AssetSource::TauriBundled(app.handle().clone())
        };

        let app_version = app.package_info().version.to_string();
        let bridge_handle = tauri::async_runtime::block_on(start_bridge(BridgeOptions {
            fixed_port: resolve_fixed_bridge_port(),
            config_dir,
            env_backend_url,
            asset_source,
            app_version,
            addr_file: resolve_addr_file(),
        }))
        .map_err(std::io::Error::other)?;

        let base_url = bridge_handle.active_base_url();
        let initial_control_origin = bridge_handle.control_base_url();
        let initial_active_origin = base_url.clone();
        let control_origin_json = serde_json::to_string(&initial_control_origin)?;
        let desktop_token_json = serde_json::to_string(&bridge_handle.desktop_token)?;
        let setup_bootstrap = format!(
            "if (window.top === window && location.origin === {control_origin_json} && location.pathname === '/__desktop/setup') {{ Object.defineProperty(globalThis, '__POCKETRISU_SETUP_TOKEN__', {{ value: {desktop_token_json}, writable: false, configurable: false }}); }}"
        );
        let initial_url = Url::parse(&format!("{base_url}/"))
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;

        app.manage(DesktopBridgeState {
            handle: Mutex::new(bridge_handle),
        });

        #[cfg(desktop)]
        {
            let menu = build_desktop_menu(app)?;
            app.set_menu(menu)?;
        }

        let nav_app_handle = app.handle().clone();
        #[allow(unused_mut)]
        let mut window_builder =
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(initial_url))
                .initialization_script(&setup_bootstrap)
                .on_navigation(move |url| {
                    let (control_origin, active_origin) = nav_app_handle
                        .try_state::<DesktopBridgeState>()
                        .and_then(|state| {
                            state
                                .handle
                                .lock()
                                .ok()
                                .map(|guard| (guard.control_base_url(), guard.active_base_url()))
                        })
                        .unwrap_or_else(|| {
                            (
                                initial_control_origin.clone(),
                                initial_active_origin.clone(),
                            )
                        });
                    is_allowed_webview_navigation(url, &control_origin, &active_origin)
                });

        #[cfg(desktop)]
        {
            window_builder = window_builder
                .title("PocketRisu")
                .inner_size(1280.0, 840.0)
                .min_inner_size(420.0, 560.0)
                .resizable(true)
                .on_new_window(|url, _features| {
                    open_external_url(&url);
                    NewWindowResponse::Deny
                })
                .on_download(|webview, event| {
                    if let DownloadEvent::Requested { destination, .. } = event {
                        let target_dir = webview
                            .app_handle()
                            .path()
                            .download_dir()
                            .ok()
                            .or_else(|| {
                                destination
                                    .parent()
                                    .filter(|p| !p.as_os_str().is_empty())
                                    .map(Path::to_path_buf)
                            })
                            .unwrap_or_else(|| {
                                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                            });
                        let abs_dir = if target_dir.is_absolute() {
                            target_dir
                        } else {
                            std::env::current_dir()
                                .unwrap_or_else(|_| PathBuf::from("."))
                                .join(target_dir)
                        };
                        let _ = std::fs::create_dir_all(&abs_dir);
                        let desired = destination
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("download.bin");
                        *destination = unique_download_path(&abs_dir, desired);
                    }
                    true
                });

            if let Ok(data_dir) = std::env::var(ENV_WEBVIEW_DATA_DIR) {
                let trimmed = data_dir.trim();
                if !trimmed.is_empty() {
                    window_builder = window_builder.data_directory(PathBuf::from(trimmed));
                }
            }
        }

        let window = window_builder.build()?;

        #[cfg(desktop)]
        {
            let window_for_close = window.clone();
            window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    // Destroy directly so closing the desktop shell never blocks on web beforeunload prompts.
                    api.prevent_close();
                    let _ = window_for_close.destroy();
                }
            });
        }
        #[cfg(not(desktop))]
        let _ = &window;

        Ok(())
    });

    #[cfg(desktop)]
    let builder = builder.on_menu_event(|app, event| match event.id().as_ref() {
        MENU_OPEN_APP => {
            if let Some(state) = app.try_state::<DesktopBridgeState>() {
                if let Ok(guard) = state.handle.lock() {
                    let target = format!("{}/", guard.active_base_url());
                    drop(guard);
                    navigate_main_window(app, target);
                }
            }
        }
        MENU_BACKEND_SETUP => {
            if let Some(state) = app.try_state::<DesktopBridgeState>() {
                if let Ok(guard) = state.handle.lock() {
                    let target = format!("{}/__desktop/setup", guard.control_base_url());
                    drop(guard);
                    navigate_main_window(app, target);
                }
            }
        }
        MENU_RELOAD => {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.eval(
                    "globalThis.__POCKETRISU_DESKTOP_NAVIGATING__ = true; window.location.reload();",
                );
            }
        }
        _ => {}
    });

    builder
        .run(tauri::generate_context!())
        .expect("error while running PocketRisu Desktop");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_download_filenames_and_deduplicates_collisions() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(
            unique_download_path(dir.path(), "../../evil:name?.bin")
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            "evil_name_.bin"
        );
        assert_eq!(
            unique_download_path(dir.path(), "CON.txt")
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            "_CON.txt"
        );
        assert_eq!(
            unique_download_path(dir.path(), "...")
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            "download.bin"
        );

        let first = unique_download_path(dir.path(), "backup.bin");
        assert_eq!(first.file_name().unwrap().to_str().unwrap(), "backup.bin");
        std::fs::write(&first, b"1").unwrap();

        let second = unique_download_path(dir.path(), "backup.bin");
        assert_eq!(
            second.file_name().unwrap().to_str().unwrap(),
            "backup (1).bin"
        );

        let long_ascii = format!("{}.risubackup", "a".repeat(250));
        let bounded_ascii = sanitize_download_filename(&long_ascii);
        assert!(bounded_ascii.ends_with(".risubackup"));
        assert!(bounded_ascii.len() <= MAX_DOWNLOAD_FILENAME_BYTES);

        let long_korean = format!("{}.charx", "가".repeat(90));
        let bounded_korean = sanitize_download_filename(&long_korean);
        assert!(bounded_korean.ends_with(".charx"));
        assert!(bounded_korean.len() <= MAX_DOWNLOAD_FILENAME_BYTES);

        let long_reserved = format!("CON.{}.txt", "a".repeat(200));
        let bounded_reserved = sanitize_download_filename(&long_reserved);
        assert!(bounded_reserved.starts_with("_CON."));
        assert!(bounded_reserved.ends_with(".txt"));
        assert!(bounded_reserved.len() <= MAX_DOWNLOAD_FILENAME_BYTES);

        let limit_dir = tempfile::tempdir().unwrap();
        std::fs::write(limit_dir.path().join("backup.bin"), b"0").unwrap();
        std::fs::write(limit_dir.path().join("backup (1).bin"), b"1").unwrap();
        std::fs::write(limit_dir.path().join("backup (2).bin"), b"2").unwrap();
        let fallback = unique_download_path_with_limit(limit_dir.path(), "backup.bin", 3);
        let fallback_name = fallback.file_name().unwrap().to_str().unwrap();
        assert!(fallback_name.starts_with("backup-"));
        assert!(fallback_name.ends_with(".bin"));
        assert!(!fallback.exists());
    }

    #[test]
    fn validates_allowed_external_urls() {
        assert!(is_allowed_external_url("https://example.com/docs"));
        assert!(is_allowed_external_url("http://127.0.0.1:6001/setup"));
        assert!(is_allowed_external_url("mailto:support@example.com"));

        assert!(!is_allowed_external_url(""));
        assert!(!is_allowed_external_url("javascript:alert(1)"));
        assert!(!is_allowed_external_url("file:///etc/passwd"));
        assert!(!is_allowed_external_url("custom://open"));
        assert!(!is_allowed_external_url("https://example.com/\r\nbad"));
        assert!(!is_allowed_external_url("https://user:pass@example.com/"));
        assert!(!is_allowed_external_url("https://example.com/a b"));
        assert!(!is_allowed_external_url("https://example.com/a\\b"));
        assert!(!is_allowed_external_url("https://example.com/\"q\""));
        assert!(!is_allowed_external_url("https://example.com:0/"));
        assert!(!is_allowed_external_url("mailto:"));
        assert!(!is_allowed_external_url("mailto://evil.example"));
        let too_long = format!("https://example.com/{}", "a".repeat(MAX_EXTERNAL_URL_LEN));
        assert!(!is_allowed_external_url(&too_long));
    }

    #[test]
    fn validates_webview_navigation_policy() {
        let ctrl = "http://127.0.0.1:41000";
        let active = "http://127.0.0.1:31001";
        let switched = "http://127.0.0.1:31002";

        for allowed in [
            "http://127.0.0.1:41000/__desktop/setup",
            "http://localhost:41000/__desktop/setup",
            "http://127.0.0.1:31001/?force_app=1",
            "http://localhost:31001/chat/123",
            "about:blank",
            "about:srcdoc",
            "blob:http://127.0.0.1:31001/550e8400-e29b-41d4-a716-446655440000",
        ] {
            let parsed = url::Url::parse(allowed).unwrap();
            assert!(
                is_allowed_webview_navigation(&parsed, ctrl, active),
                "expected navigation to be allowed: {allowed}"
            );
        }

        for denied in [
            "https://example.com/",
            "http://192.168.1.25:6001/",
            "http://127.0.0.1:31002/",
            "http://127.0.0.1:6001/",
            "https://127.0.0.1:31001/",
            "http://user:pass@127.0.0.1:31001/",
            "blob:https://evil.example/550e8400-e29b-41d4-a716-446655440000",
            "blob:http://127.0.0.1:31002/550e8400-e29b-41d4-a716-446655440000",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "mailto:support@example.com",
            "about:blank?bad=1",
            "about:config",
        ] {
            let parsed = url::Url::parse(denied).unwrap();
            assert!(
                !is_allowed_webview_navigation(&parsed, ctrl, active),
                "expected navigation to be denied: {denied}"
            );
        }

        let switched_url = url::Url::parse("http://127.0.0.1:31002/").unwrap();
        assert!(is_allowed_webview_navigation(&switched_url, ctrl, switched));
        let old_url = url::Url::parse("http://127.0.0.1:31001/").unwrap();
        assert!(!is_allowed_webview_navigation(&old_url, ctrl, switched));
    }
}
