#!/usr/bin/env bash
# Termux / Android ARM64 launcher for the zero-Node PocketRisu Rust server package.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR"

PORT="${PORT:-16177}"
if ! [[ "$PORT" =~ ^[0-9]+$ ]] || [ "$PORT" -lt 1 ] || [ "$PORT" -gt 65535 ]; then
    echo "[PocketRisu] Invalid PORT '$PORT' (expected 1..65535); using 16177." >&2
    PORT=16177
fi

if [ ! -x ./pocketrisu-server ]; then
    chmod +x ./pocketrisu-server ./pocketrisu-backup 2>/dev/null || true
fi

echo "[PocketRisu] Starting Rust server on http://127.0.0.1:${PORT}"
exec ./pocketrisu-server --port "$PORT" --dist ./dist --save ./save
