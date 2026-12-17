# PocketRisu Rust backend

`pocketrisu-server` is the Rust port of `server/node/server.cjs` and its helpers, keeping wire-level compatibility with the Svelte frontend and the compatibility test suite (`test/compat/*.test.ts`). The offline backup CLI (`pocketrisu-backup`) remains a separate workspace member in `backup/`.

## Running the server

From the repository root, use a Rust toolchain with a working native linker:

```sh
pnpm install --frozen-lockfile
pnpm build
cargo run --locked --manifest-path server/rust/Cargo.toml -- --port 16177 --dist dist --save ./save
```

The same build/run steps are available as `pnpm build:rust` and `pnpm runserver:rust`.

CLI options:

- `--dist <dir>` — serve the built frontend from `<dir>` (`index.html` with `globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true` injection and static assets). Without `--dist`, only API routes and `/healthz` are served.
- `--port <port>` — listen port (default `16177`, env `PORT`).
- `--host <ip>` / `--bind <ip:port>` — bind address (default loopback; `HOST` env is honoured when neither flag is given). Non-loopback addresses are rejected unless you opt in.
- `--allow-non-loopback` — allow a non-loopback `--host`/`--bind`/`HOST` for LAN or Docker self-hosting (env `POCKETRISU_ALLOW_NON_LOOPBACK=1`).
- `--tls-cert <file>` / `--tls-key <file>` — serve HTTPS (PEM pair). With neither flag, `server/node/ssl/certificate/server.crt` + `server.key` under the current directory are used when present, exactly like `server/node/server.cjs`; no certificate pair means plain HTTP.
- `--no-tls` — never enable HTTPS, even when a certificate pair is present.
- `--save <dir>` — save directory containing `risuai.db`, `inlays/`, `logs/`, `model-jobs/`, and `__password` (default `./save`).

At startup the server prints `listening on http://127.0.0.1:<port>` (or `listening on https://…` when TLS is active) on stdout. `SIGINT`, `SIGTERM`, and `SIGHUP` flush pending debounced database writes, drain buffered logs, and checkpoint the SQLite WAL before exiting cleanly.

## Tests

Rust unit and HTTP integration tests:

```sh
cargo test --locked --manifest-path server/rust/Cargo.toml --workspace
```

Compatibility suite against the Rust server (requires `cargo build --manifest-path server/rust/Cargo.toml` first):

```sh
POCKETRISU_RUST_SERVER=1 pnpm exec vitest run --config vitest.config.compat.ts
```

Env/fixture-gated compat tests skip unless their external prerequisites are provided: `POCKETRISU_RUST_BACKUP_BIN` (see below), `RISU_ACCOUNT_SESSION` (live `sv.risuai.xyz` contract test), and `test/fixtures/upstream/upstream-backup.bin` (untracked upstream fixture).

## Offline backup checks

See [the backup CLI documentation](backup/README.md) for its supported unencrypted `.bin` format and limits. Use a backup **copy** and a new output path in a private directory. `inspect` validates the outer container only; `roundtrip` preserves the inner save bytes without decoding them or writing anything to an app database.

```sh
cargo build --locked --manifest-path server/rust/Cargo.toml -p pocketrisu-backup
```

Set `POCKETRISU_RUST_BACKUP_BIN` to the **absolute path** to `server/rust/target/debug/pocketrisu-backup` (append `.exe` on Windows), then run the Node↔Rust interop gate:

```sh
POCKETRISU_RUST_BACKUP_BIN="$PWD/server/rust/target/debug/pocketrisu-backup" \
  pnpm exec vitest run --config vitest.config.compat.ts test/compat/rust-backup-interop.test.ts
```

When also setting `POCKETRISU_RUST_SERVER=1`, build the full workspace (`--workspace`, not `-p pocketrisu-backup` alone) since that runs the suite Rust server → Rust CLI → Rust server.

The gate skips when `POCKETRISU_RUST_BACKUP_BIN` is unset and fails if the configured executable does not work.
