<p align="center">
  <strong>English</strong> | <a href="../ko/termux.md">한국어</a> | <a href="../de/termux.md">Deutsch</a> | <a href="../cn/termux.md">简体中文</a> | <a href="../es/termux.md">Español</a> | <a href="../vi/termux.md">Tiếng Việt</a> | <a href="../zh-Hant/termux.md">繁體中文</a>
</p>

# Termux Installation Guide

This guide explains how to run PocketRisu on an Android phone using Termux. The intended use pattern is to open `http://localhost:6001` (Node) or `http://127.0.0.1:16177` (Rust) in the phone's own browser.

- [1. Prerequisites](#1-prerequisites) — Termux and system requirements
- [2. Prebuilt Packages (Recommended)](#2-prebuilt-packages-recommended) — download and run without building
- [3. Build from Source (Fallback)](#3-build-from-source-fallback) — compile locally in Termux
- [4. Run and Connect](#4-run-and-connect) — open from the phone's browser
- [5. Keep It Running](#5-keep-it-running) — survive screen-off
- [6. Update](#6-update) — manual update preserving `save/`
- [7. Limitations](#7-limitations) — features that do not work on Termux


## System Requirements

| Item              | Minimum         | Recommended                |
| ----------------- | --------------- | -------------------------- |
| **Android**       | 7.0 (API 24)    | 10 or newer                |
| **CPU**           | ARM64           | ARM64                      |
| **RAM**           | 1 GB (Rust) / 2 GB (Node) | 4 GB or more     |
| **Free storage**  | 500 MB (prebuilt) / 2 GB (build) | 4 GB or more |

Prebuilt ARM64 packages are published on GitHub Releases. The **Rust server package** needs no Node.js or compilation at all; the **Node portable package** skips frontend bundling and only compiles `better-sqlite3` once on first start against Termux's `nodejs-lts`. Building from source takes roughly **10 to 40 minutes** depending on phone performance.


---

## 1. Prerequisites

### Install Termux

Install Termux from one of:

- **F-Droid (recommended)**: https://f-droid.org/packages/com.termux/
- **GitHub Releases**: https://github.com/termux/termux-app/releases
- **Google Play**: https://play.google.com/store/apps/details?id=com.termux&hl=en&pli=1


---

## 2. Prebuilt Packages (Recommended)

Download one of the Android ARM64 archives from the [Releases page](https://github.com/PocketRisu/PocketRisu/releases):

| Backend | File | Requirements |
| ------- | ---- | ------------ |
| **Rust server (recommended)** | `pocketrisu-server-vX.X.X-android-arm64.tar.gz` | None (zero-Node, zero-build) |
| **Node server** | `PocketRisu-vX.X.X-android-arm64.tar.gz` | `nodejs-lts`, `python`, `make`, `clang` (builds `better-sqlite3` on first run) |

### Option A: Rust server (no build)

```bash
tar -xzf pocketrisu-server-vX.X.X-android-arm64.tar.gz
cd pocketrisu-server-vX.X.X-android-arm64
./start.sh
```

Then open `http://127.0.0.1:16177` in your phone's browser.

### Option B: Node portable package

```bash
pkg install -y nodejs-lts python make clang
tar -xzf PocketRisu-vX.X.X-android-arm64.tar.gz
cd PocketRisu-vX.X.X-android-arm64
./start.sh
```

On the first launch, `start.sh` checks `better-sqlite3` and compiles it for Termux's installed `nodejs-lts` ABI with `GYP_DEFINES="android_ndk_path=''"`. Subsequent starts launch immediately on `http://localhost:6001`.

---

## 3. Build from Source (Fallback)

If no prebuilt archive is available for your target device, build directly in Termux:

```bash
pkg install -y git && \
  git clone https://github.com/PocketRisu/PocketRisu.git && \
  cd PocketRisu && \
  bash scripts/termux/build.sh
```

The command takes care of:

1. Installing `git`
2. Cloning the PocketRisu repository
3. Installing build dependencies (`nodejs-lts`, `python`, `make`, `clang`, `pnpm`, etc.)
4. `pnpm install` — JavaScript dependencies and native module compilation
5. `pnpm build` — frontend bundling

When the build finishes, you'll see:

```
Build OK. Start the server with:
  node server/node/server.cjs

Then open this address in the phone's own browser:
  http://localhost:6001
```


---

## 4. Run and Connect

If you built from source, start the server from the repo directory:

```bash
node server/node/server.cjs
```

Once the server boot log appears, open the phone's browser (Chrome, Firefox, etc.) and navigate to:

```
http://localhost:6001
```

The PocketRisu UI should load. `localhost` is automatically treated as a secure context by the browser, so clipboard, `crypto.subtle`, and other secure-context APIs work normally.

Stop the server with `Ctrl + C`.


---

## 5. Keep It Running

To keep the server alive when the screen turns off or you switch to other apps, enable Termux's wake lock:

```bash
termux-wake-lock
```

The Termux notification will show the wake-lock indicator, and the server continues to run even with the screen off.

Release with: `termux-wake-unlock`

> Android may still kill Termux under memory pressure. For long-running use, exclude Termux from your phone's battery optimization settings.


---

## 6. Update

Automatic in-app updates and `scripts/updater.cjs` are intentionally disabled on Android/Termux so they never download glibc `linux-*` packages.

### Prebuilt packages

1. Stop the running server with `Ctrl + C`.
2. Back up your `save/` folder (and `backups/` or any custom inlay folder if you configured one).
3. Extract the new Android ARM64 archive into a fresh directory. Verify its checksum against `SHA256SUMS.txt` from the release page.
4. Copy your backed-up `save/` (and `backups/`) into the new directory and run `./start.sh`.

### Source installs

Stop the running server with `Ctrl + C`, then run:

```bash
cd ~/PocketRisu && \
  git pull --ff-only && \
  GYP_DEFINES="android_ndk_path=''" pnpm install --frozen-lockfile && \
  NODE_OPTIONS="--max-old-space-size=2048" pnpm build
```

Each step runs only if the previous one succeeded, so the command stops at the first error instead of rebuilding the old version without updated sources. When the build completes, start the server again with `node server/node/server.cjs`.

- `pnpm install` applies dependency changes in the new version. Run it on every update; it finishes right away when nothing changed.
- `GYP_DEFINES` is the same Termux setting the build script uses. It is needed when native modules such as `better-sqlite3` are recompiled.

### If `git pull` fails

If `git pull` stops with `Your local changes to the following files would be overwritten by merge` or `Not possible to fast-forward`, reset the source to the latest version with the following command, then run the update command above again:

```bash
cd ~/PocketRisu && git fetch origin && git reset --hard origin/main
```

The `save/` and `backups/` folders are not tracked by git, so chats, characters, and settings stay as they are. Any edits you made to source files (a changed port, dependencies changed with `pnpm add`, and so on) are discarded.


---

## 7. Limitations

**Quick Tunnel (Cloudflare auto tunnel) does not work on Termux.** The `cloudflared` binary is incompatible with Termux's DNS and TLS environment.

PocketRisu detects the Termux environment automatically and shows a warning in the Remote Access menu, hiding the start button.


---

← [Back to README](../../README.md)
