#!/usr/bin/env bash
# Build PocketRisu (Rust backend + web frontend) on Termux.
# Usage (from PocketRisu repo root): bash scripts/termux/build-rust.sh
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
cd "$REPO_ROOT" || exit 1

if [ ! -f package.json ] || [ ! -d server/rust ]; then
    echo "Run from the PocketRisu repo root." >&2
    exit 1
fi

if ! command -v pkg >/dev/null 2>&1; then
    echo "Termux 'pkg' command not found. This script must run inside Termux." >&2
    exit 1
fi

echo "[1/5] Installing Termux packages..."
pkg install -y rust nodejs-lts python make clang pkg-config binutils tar curl

echo "[2/5] Enabling pnpm via corepack..."
for cmd in cargo node corepack; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "Missing required build tool '$cmd'." >&2
        exit 1
    fi
done
corepack enable
corepack install --global pnpm@10

echo "[3/5] Termux wake lock (best effort)..."
trap 'termux-wake-unlock 2>/dev/null || true' EXIT
termux-wake-lock 2>/dev/null || true

# Termux nodejs-lts gyp references android_ndk_path without defining it.
export GYP_DEFINES="android_ndk_path=''"

echo "[4/5] Installing frontend dependencies and building dist/..."
pnpm install --frozen-lockfile
NODE_OPTIONS="--max-old-space-size=2048" pnpm build

echo "[5/5] Building Rust server binaries (release)..."
cargo build --release --locked --manifest-path server/rust/Cargo.toml --workspace

cat <<'EOF'

Build OK. Start the Rust server with:
  ./server/rust/target/release/pocketrisu-server --dist dist --save ./save --port 16177

Then open this address in the phone's own browser:
  http://127.0.0.1:16177
EOF
