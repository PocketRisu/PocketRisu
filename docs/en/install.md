<p align="center">
  <strong>English</strong> | <a href="../ko/install.md">한국어</a> | <a href="../de/install.md">Deutsch</a> | <a href="../cn/install.md">简体中文</a> | <a href="../es/install.md">Español</a> | <a href="../vi/install.md">Tiếng Việt</a> | <a href="../zh-Hant/install.md">繁體中文</a>
</p>

# Installation Guide

PocketRisu can be installed in four ways.

- [1. Portable Package](#1-portable-package) — Pre-compiled binary. No Node.js required.
- [2. Docker](#2-docker) — Container environment.
- [3. Install Script](#3-install-script) — Automatic build from source. For Linux/macOS servers.
- [4. Git Clone](#4-git-clone) — Manual source build. For developers / advanced users.


## System Requirements

| Item        | Minimum             | Recommended                  |
| ----------- | ------------------- | ---------------------------- |
| **CPU**     | 1 core              | 2+ cores                     |
| **RAM**     | 1 GB (run only)     | 4+ GB (build included)       |
| **Disk**    | 1 GB                | 2+ GB                        |
| **Node.js** | 22.12+              | (not required for portable/Docker) |

The portable package and Docker do not require a build step and can run on 1 GB of RAM. Direct builds (Git Clone, install script) consume significant memory during build, so 4 GB or more is recommended.


---

## 1. Portable Package

Download and run a pre-compiled binary. No Node.js, Docker, or other tools required. Supports Windows, macOS (Apple Silicon), and Linux (x64/ARM).

### Download

Get the file for your OS from the [Releases page](https://github.com/PocketRisu/PocketRisu/releases).

| OS                      | File                                      |
| ----------------------- | ----------------------------------------- |
| Windows (x64)           | `PocketRisu-vX.X.X-win-x64.zip`           |
| macOS (Apple Silicon)   | `PocketRisu-vX.X.X-macos-arm64.tar.gz`    |
| Linux (x64)             | `PocketRisu-vX.X.X-linux-x64.tar.gz`      |
| Linux (ARM)             | `PocketRisu-vX.X.X-linux-arm64.tar.gz`    |
| Android / Termux (ARM64, Rust) | `pocketrisu-server-vX.X.X-android-arm64.tar.gz` |
| Android / Termux (ARM64, Node) | `PocketRisu-vX.X.X-android-arm64.tar.gz` |

See the [Termux guide](./termux.md) for Android ARM64 setup and manual update instructions (automatic updater scripts are disabled on Android/Termux).

### Run

**Windows**

Extract the zip and double-click `PocketRisu.exe`. A browser opens automatically at `http://localhost:6001`.

**macOS**

```bash
tar -xzf PocketRisu-vX.X.X-macos-arm64.tar.gz
xattr -cr PocketRisu-vX.X.X-macos-arm64
open PocketRisu-vX.X.X-macos-arm64/PocketRisu.app
```

The `xattr` command is a one-time step to bypass the "Apple cannot verify" warning.

**Linux**

```bash
tar -xzf PocketRisu-vX.X.X-linux-*.tar.gz
cd PocketRisu-vX.X.X-linux-*
./start.sh
```

Open `http://localhost:6001` in your browser.

On a fresh Node server, enter the initial setup code from the server console before creating your password. The code expires after 15 minutes. Restart the server to get a new code if it expires.

### Headless Server (One-line Download)

For Linux/macOS servers without a GUI, fetch and run the latest version in one command.

**Linux (x64):**

```bash
VERSION=$(curl -s https://api.github.com/repos/PocketRisu/PocketRisu/releases/latest | grep -o '"tag_name":"[^"]*"' | cut -d'"' -f4)
curl -fsSL "https://github.com/PocketRisu/PocketRisu/releases/download/${VERSION}/PocketRisu-${VERSION}-linux-x64.tar.gz" -o pocketrisu.tar.gz
tar -xzf pocketrisu.tar.gz && rm pocketrisu.tar.gz
cd PocketRisu-${VERSION}-linux-x64
./start.sh
```

**Linux (ARM):** Replace `linux-x64` with `linux-arm64` in the command above.

**macOS (Apple Silicon):**

```bash
VERSION=$(curl -s https://api.github.com/repos/PocketRisu/PocketRisu/releases/latest | grep -o '"tag_name":"[^"]*"' | cut -d'"' -f4)
curl -fsSL "https://github.com/PocketRisu/PocketRisu/releases/download/${VERSION}/PocketRisu-${VERSION}-macos-arm64.tar.gz" -o pocketrisu.tar.gz
tar -xzf pocketrisu.tar.gz && rm pocketrisu.tar.gz
xattr -cr PocketRisu-${VERSION}-macos-arm64
cd PocketRisu-${VERSION}-macos-arm64
./start.sh
```

### Update

Stop the server, back up the `save/` folder, and install a release you have verified. Restore the `save/` folder before starting the new installation.

Quick Tunnel requires a local installation of Cloudflare's verified `cloudflared` binary.


---

## 2. Docker

Runs on a system with Docker or Docker Desktop installed.

### Install Docker

- **Windows / macOS**: Install [Docker Desktop](https://www.docker.com/products/docker-desktop/).
- **Linux**:
  ```bash
  curl -fsSL https://get.docker.com | sh
  ```

### Run

```bash
curl -fsSL https://raw.githubusercontent.com/PocketRisu/PocketRisu/main/docker-compose.yml -o docker-compose.yml
docker compose up -d
```

Open `http://localhost:6001` in your browser.

On first run, an initial setup code (valid for 15 minutes) is printed to the container logs for setting the password:

```bash
docker compose logs
```

### Build from Source

When working from a cloned repository, you can build locally instead of pulling the published image:

```bash
docker compose -f docker-compose.yml -f docker-compose.build.yml up -d --build
```

### Update

```bash
docker compose pull && docker compose up -d
```

### Data Location

Primary data (chats, characters, settings, etc.) is stored in the Docker volume `risuai-save` (`/app/save`), and server-side backups (`.bin`) are stored in `risuai-backups` (`/app/backups`). Both volumes are preserved across updates.

To hide public usage statistics and stop fetching them, set the server environment variable `RISU_PUBLIC_STATS_CHECK=false` and restart. Update checks are controlled separately by `RISU_UPDATE_CHECK`.


---

## 3. Install Script

Fetches the source and builds automatically with Node.js. Runs on Linux/macOS servers. Use this if you want to manage updates via `git pull`.

### Prerequisites

Node.js 22.12 or later is required:

```bash
node --version
# v22.12.0 or later
```

Install from the [official Node.js site](https://nodejs.org/) if not present.

### Install

```bash
curl -fsSL https://raw.githubusercontent.com/PocketRisu/PocketRisu/main/install.sh | bash
```

A status message is shown when installation finishes.

### Start Server

```bash
cd ~/pocketrisu
pnpm runserver
```

Open `http://localhost:6001` in your browser.

### Update

```bash
cd ~/pocketrisu
./update.sh
```

> **One-time note for v1.5.x → v1.6.0**: If you installed via `install.sh` during the Risuai-NodeOnly era (v1.5.x or earlier), replace `update.sh` with the new version once before your first v1.6.0 update. (The repository was renamed to PocketRisu, and the old `update.sh` cannot find the new source directory.)
>
> ```bash
> curl -fsSL https://raw.githubusercontent.com/PocketRisu/PocketRisu/main/update.sh -o update.sh && chmod +x update.sh
> ./update.sh
> ```
>
> Subsequent updates run with `./update.sh` as usual.


---

## 4. Git Clone

Manually clone and build the source. For developers who need to modify or debug code.

```bash
git clone https://github.com/PocketRisu/PocketRisu.git
cd PocketRisu
pnpm install
pnpm build
pnpm runserver
```

Open `http://localhost:6001` in your browser.

### Update

```bash
git pull
pnpm install
pnpm build
# Restart server
pnpm runserver
```


---

← [Back to README](../../README.md)
