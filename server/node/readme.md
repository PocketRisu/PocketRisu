# PocketRisu Node Server

This directory contains the reference Node.js server (`server.cjs` and its helpers) for self-hosting PocketRisu.

A wire-compatible Rust port (`pocketrisu-server`) lives in [`../rust/`](../rust/README.md) and passes the shared compatibility test suite (`POCKETRISU_RUST_SERVER=1 pnpm exec vitest run --config vitest.config.compat.ts`).
