#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
if ! command -v pnpm >/dev/null 2>&1; then
    npm install -g pnpm
fi
pnpm install --frozen-lockfile || pnpm install
NODE_OPTIONS="--max-old-space-size=4096" pnpm run build
exec node server/node/server.cjs
