# PocketRisu Client Apps (Tauri 2: macOS, Windows, Android)

Native Tauri 2 client shells for connecting **macOS**, **Windows**, and **Android** devices to a single self-hosted PocketRisu backend server.

## Architecture: 1 Central Backend + Multi-Platform Clients

All user data (SQLite database, characters, chats, assets, password auth, backups, and AI model jobs) lives on your self-hosted PocketRisu backend (`server/node/server.cjs`, or the wire-compatible Rust server `pocketrisu-server` in `server/rust`). Each client app embeds the Svelte frontend (`dist/`) and starts an in-process Rust `axum` loopback bridge (`127.0.0.1:31000..46999`) that proxies `/api/*`, `/proxy*`, `/hub-proxy/*`, SSE streams, and WebSockets to the configured backend URL:

- **Stable Per-Backend Loopback Origins & Cookie Isolation**: Each backend URL gets a deterministic loopback port and `__pr_<hash>_` cookie namespace so `localStorage`, IndexedDB, and session cookies stay isolated across multiple servers.
- **No Native Local Database**: Client apps do not embed SQLite or run local Node processes; connecting another device to the same backend shares the exact same library and active generations.
- **Server Discovery & Switching**:
  - When a backend is unreachable (or first launched on mobile/remote devices), the client redirects to the built-in **Backend Setup** page (`/__desktop/setup`).
  - Inside the app, open **Settings → Remote Access → Backend Server Settings** (or the **Backend Server Settings** button on login/connection error dialogs) at any time to switch servers. On desktop, **PocketRisu → Backend Settings…** in the menu bar also opens it.
- **Android Downloads**: Server exports (e.g. `/api/backup/export`) and client-generated exports (`.charx`, `.risum`, `.risup`, `.json`, staged via same-origin `/__client/download`) stream natively into Android `Downloads` via `MainActivity.kt`.

> **Note**: Two wire-compatible server implementations are maintained: `server/node/server.cjs` (`pnpm runserver`) and the Rust `pocketrisu-server` (`server/rust`, `pnpm build:rust` then `pnpm runserver:rust`). **Both implement the full PocketRisu application API** (password/JWT auth and sessions, SQLite storage, character/chat/asset routes, backups, update and tunnel endpoints, AI model jobs, proxy streams, SSE and WebSockets) and are verified against the same compatibility suite (`test/compat/`, `POCKETRISU_RUST_SERVER=1 pnpm test:compat`). Older `pocketrisu-server` prototype builds served only `/healthz` and static files; those legacy binaries are what the setup page reports as a "limited" backend. Connect client apps to either current backend (also available via Docker or a portable release).

---

## 1. Central Backend Server Setup

Start the PocketRisu backend on your host machine or server (binds all interfaces on port `6001` by default; optional `HOST` env var restricts binding):

```sh
corepack pnpm run runserver
```

The Rust implementation serves the same API and the same `save/` directory (it binds `127.0.0.1:16177` by default; pass `--host`/`--port`/`--save`, `--allow-non-loopback` for LAN or Docker binds, and `--tls-cert`/`--tls-key` for HTTPS):

```sh
corepack pnpm run build:rust     # builds server/rust (pocketrisu-server)
corepack pnpm run runserver:rust # serves http://127.0.0.1:16177
```

At startup the server prints its local and LAN addresses (for example `http://192.168.x.x:6001/`). You can also inspect and copy the detected **Local Network (Same Wi-Fi / LAN)** URLs or start a **Cloudflare Quick Tunnel** from **Settings → Remote Access**.

- **Same PC (macOS / Windows)**: `http://127.0.0.1:6001`
- **Same Wi-Fi / LAN (Android / other PCs)**: `http://<server-lan-ip>:6001`
- **Remote / Tailscale**: `https://<machine>.<tailnet>.ts.net` (via `tailscale serve --bg http://localhost:6001`), HTTPS reverse proxy, or Quick Tunnel URL.

---

## 2. Desktop Clients (macOS & Windows)

Run desktop development mode (Vite HMR + Tauri window):

```sh
corepack pnpm run tauri:dev
```

Build packaged desktop installers (`.dmg`/`.app` on macOS, `.msi`/`.exe` on Windows):

```sh
corepack pnpm run tauri:build
# Or executable only without installers:
corepack pnpm run tauri:build:nobundle
```

---

## 3. Android Client (`.apk`)

Prerequisites:
- Rust Android targets (`aarch64-linux-android`, `armv7-linux-androideabi`, `i686-linux-android`, `x86_64-linux-android`)
- Java 17/21/25 (e.g. Android Studio JBR, not OpenJDK 27+)
- Android SDK platform 37.0 and NDK `28.2.13676358` (`ANDROID_HOME`, `NDK_HOME`)

Build a release APK (arm64, or universal for all ABIs):

```sh
corepack pnpm run tauri:android:build
# Or universal multi-ABI APK:
corepack pnpm run tauri:android:build:universal
```

By default, release APKs sign with the Android debug keystore so sideloading works immediately. To sign with a release keystore, set `POCKETRISU_ANDROID_KEYSTORE_PATH`, `POCKETRISU_ANDROID_KEYSTORE_PASSWORD`, `POCKETRISU_ANDROID_KEY_ALIAS`, and `POCKETRISU_ANDROID_KEY_PASSWORD`.
Debug-signed APKs from separate CI runs cannot update each other; use a persistent release keystore for upgradeable builds. Android 7–9 asks for storage permission before saving to the public Downloads folder. Android 17 asks for local network permission to connect to LAN servers; if setup appears before permission is granted, tap **Retry Current** afterward.

---

## Verification & Environment Variables

Run Rust bridge & config tests (full desktop build, or headless without WebView/GTK system libraries):

```sh
cargo test --locked --manifest-path src-tauri/Cargo.toml
cargo test --locked --no-default-features --manifest-path src-tauri/Cargo.toml
```

Optional desktop environment variables:
- `POCKETRISU_BACKEND_URL` — Override the target backend URL on launch (for example `http://127.0.0.1:6123`).
- `POCKETRISU_BACKEND_CA_CERT` — Path to a PEM-encoded CA certificate to trust for self-hosted/LAN HTTPS backends.
- `POCKETRISU_DESKTOP_CONFIG_DIR` — Override where `backend.json` is stored.
- `POCKETRISU_DESKTOP_WEBVIEW_DATA_DIR` — Override WebView profile storage directory.
- `POCKETRISU_DESKTOP_BRIDGE_PORT` — Legacy fixed port. It is excluded from new backend origin assignments to prevent sharing previous WebView storage.

The bridge isolates browser storage by backend. Data left on a legacy fixed port is not automatically transferred to the new per-backend origin. Cookie namespaces now use SHA-256, so existing backend sessions require signing in again. In a headless host, the setup page can accept the bridge handle's control token manually; the token is never returned in the HTML response.
- `POCKETRISU_DESKTOP_BRIDGE_ADDR_FILE` — Write the active loopback bridge URL to a file once listening.
