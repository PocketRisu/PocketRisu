#!/usr/bin/env bash
# Build PocketRisu (Rust backend + web frontend) on Termux.
# Usage (from PocketRisu repo root): bash scripts/termux/build-rust.sh
set -euo pipefail

if [ ! -f package.json ] || [ ! -d server/rust ]; then
    echo "Run from the PocketRisu repo root."
    exit 1
fi

echo "[1/5] Installing Termux packages..."
pkg install -y rust nodejs-lts clang pkg-config binutils tar curl

echo "[2/5] Enabling pnpm via corepack..."
corepack enable
corepack install --global pnpm@10

echo "[3/5] Termux wake lock (best effort)..."
termux-wake-lock 2>/dev/null || true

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
