#!/usr/bin/env bash
# Termux / Android ARM64 launcher for the PocketRisu Node portable package.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR" || exit 1

if ! command -v node >/dev/null 2>&1; then
    echo "[PocketRisu] Node.js is not installed. Run: pkg install -y nodejs-lts" >&2
    exit 1
fi

PORT="${PORT:-6001}"
if ! [[ "$PORT" =~ ^[1-9][0-9]{0,4}$ ]] || [ "$PORT" -gt 65535 ]; then
    echo "[PocketRisu] Invalid PORT '$PORT' (expected 1..65535); using 6001." >&2
    PORT=6001
fi

# better-sqlite3 uses the V8 C++ API (not N-API), so build it once against the
# installed Termux nodejs-lts ABI if missing or mismatched (e.g. after pkg upgrade).
if ! PROBE_ERR="$(node -e "const D = require('better-sqlite3'); new D(':memory:').close();" 2>&1)"; then
    PROBE_SUMMARY="$(printf '%s\n' "$PROBE_ERR" | head -n 3)"
    echo "[PocketRisu] better-sqlite3 could not load on this Termux Node.js runtime ($(node -v)):" >&2
    [ -n "$PROBE_SUMMARY" ] && printf '%s\n' "$PROBE_SUMMARY" >&2
    echo "[PocketRisu] Rebuilding better-sqlite3 for this Termux Node.js ABI (also required once after a nodejs-lts upgrade)..." >&2
    for cmd in npm python make clang; do
        if ! command -v "$cmd" >/dev/null 2>&1; then
            echo "[PocketRisu] Missing build tool '$cmd'. Run: pkg install -y nodejs-lts python make clang" >&2
            exit 1
        fi
    done
    # Termux nodejs-lts gyp references android_ndk_path without defining it.
    export GYP_DEFINES="android_ndk_path=''"
    npm --prefix "$SCRIPT_DIR/node_modules/better-sqlite3" run build-release || {
        echo "[PocketRisu] Failed to build better-sqlite3." >&2
        echo "[PocketRisu] Ensure build tools are installed: pkg install -y nodejs-lts python make clang" >&2
        exit 1
    }
fi

export PORT
echo "[PocketRisu] Starting Node server on http://localhost:${PORT}"
exec node server/node/server.cjs
