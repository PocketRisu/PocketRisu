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

pub fn is_allowed_external_url(raw: &str) -> bool {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https" | "mailto")
}

#[cfg(all(feature = "desktop-shell", desktop))]
fn open_external_url(url: &Url) {
    let raw = url.as_str();
    if !is_allowed_external_url(raw) {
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
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    if is_windows_reserved_stem(stem) {
        return format!("_{trimmed}");
    }
    trimmed.to_string()
}

pub fn unique_download_path(dir: &Path, desired_name: &str) -> PathBuf {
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
    for idx in 1..10_000 {
        let candidate_name = match ext {
            Some(ext) => format!("{stem} ({idx}).{ext}"),
            None => format!("{stem} ({idx})"),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    initial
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
        let control_origin_json = serde_json::to_string(&bridge_handle.control_base_url())?;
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

        #[allow(unused_mut)]
        let mut window_builder =
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(initial_url))
                .initialization_script(&setup_bootstrap);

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
    }

    #[test]
    fn validates_allowed_external_urls() {
        assert!(is_allowed_external_url("https://example.com/docs"));
        assert!(is_allowed_external_url("http://127.0.0.1:6001/setup"));
        assert!(is_allowed_external_url("mailto:support@example.com"));

        assert!(!is_allowed_external_url("javascript:alert(1)"));
        assert!(!is_allowed_external_url("file:///etc/passwd"));
        assert!(!is_allowed_external_url("custom://open"));
        assert!(!is_allowed_external_url("https://example.com/\r\nbad"));
    }
}
