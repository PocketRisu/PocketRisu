'use strict';

const Database = require('better-sqlite3');
const path = require('path');
const fs = require('fs');
const { createChunkStore } = require('./chunkStore.cjs');

const saveDir = path.join(process.cwd(), 'save');
if (!fs.existsSync(saveDir)) {
    fs.mkdirSync(saveDir, { recursive: true });
}
const dbPath = path.join(saveDir, 'risuai.db');
// Route SQLite temp files (VACUUM's transient DB copy, spilled temp tables) to
// the save dir. The default /tmp is absent on Termux and is RAM-backed tmpfs in
// Docker, where a multi-GB vacuum copy turns into an OOM kill. Same-disk also
// means the optimize endpoint's free-space check covers the temp file too.
if (!process.env.SQLITE_TMPDIR) {
    process.env.SQLITE_TMPDIR = saveDir;
}
const db = new Database(dbPath);

// WAL mode: better concurrent read performance, single-writer
db.pragma('journal_mode = WAL');
db.pragma('synchronous = NORMAL');
db.pragma('cache_size = -64000');       // 64 MB (default 2 MB) — reduce disk I/O for large blobs
db.pragma('temp_store = MEMORY');       // keep temp tables in RAM
db.pragma('busy_timeout = 5000');       // wait up to 5 s on lock contention
db.pragma('mmap_size = 268435456');     // 256 MB memory-mapped I/O for faster reads
// Cap WAL file size after a reset checkpoint. Without this, a one-time spike
// (backup import, VACUUM, large asset upload) leaves the -wal file permanently
// at its peak size since RESTART/TRUNCATE rewind the writer but never shrink
// the file unless this limit is set.
db.pragma('journal_size_limit = 268435456');  // 256 MB

// ─── KV table (replaces /save/ hex files) ────────────────────────────────────
db.exec(`
  CREATE TABLE IF NOT EXISTS kv (
    key        TEXT    PRIMARY KEY,
    value      BLOB    NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER) * 1000)
  )
`);

// Entity tables (characters, chats, settings, presets, modules) were used in
// a previous version. The tables are no longer created or used, but existing
// databases may still contain them. They are left in place (orphaned) to avoid
// destructive DDL on upgrade. clearEntities() handles cleanup during import.

// Tracks completed save-folder SQLite migration/import atomically inside the
// database so stale legacy hex files left in /save/ cannot repopulate SQLite
// on restart even if save/.migrated_to_sqlite could not be written.
db.exec(`
  CREATE TABLE IF NOT EXISTS save_migration_state (
    slot         INTEGER PRIMARY KEY CHECK (slot = 1),
    completed_at TEXT    NOT NULL
  )
`);
const stmtHasSaveMigrationCompleted = db.prepare(`SELECT 1 FROM save_migration_state WHERE slot = 1`);
const stmtMarkSaveMigrationCompleted = db.prepare(
    `INSERT OR REPLACE INTO save_migration_state (slot, completed_at) VALUES (1, ?)`
);

function isSaveMigrationCompleted() {
    return Boolean(stmtHasSaveMigrationCompleted.get());
}

function markSaveMigrationCompleted(completedAt = new Date().toISOString()) {
    stmtMarkSaveMigrationCompleted.run(completedAt);
}

// ─── Migration: /save/ hex files → kv table ──────────────────────────────────
const savePath = path.join(process.cwd(), 'save');
const migrationMarker = path.join(process.cwd(), 'save', '.migrated_to_sqlite');

function migrateFromSaveDir() {
    if (!fs.existsSync(savePath)) return;
    if (fs.existsSync(migrationMarker)) return;
    if (isSaveMigrationCompleted()) {
        try {
            fs.writeFileSync(migrationMarker, new Date().toISOString(), 'utf-8');
        } catch (err) {
            console.warn(`[DB] Migration already recorded in SQLite, but failed to write migration marker at ${migrationMarker}: ${err?.message || err}`);
        }
        return;
    }

    const hexRegex = /^[0-9a-fA-F]+$/;
    let files;
    try {
        files = fs.readdirSync(savePath);
    } catch {
        return;
    }

    const hexFiles = files.filter(f => hexRegex.test(f));
    if (hexFiles.length === 0) return;

    console.log(`[DB] Migrating ${hexFiles.length} file(s) from /save/ to SQLite...`);

    const insert = db.prepare(
        `INSERT OR IGNORE INTO kv (key, value, updated_at) VALUES (?, ?, ?)`
    );
    const hasKvRow = db.prepare(`SELECT 1 FROM kv WHERE key = ?`);
    const hasManifest = db.prepare(`SELECT 1 FROM manifest_chunks WHERE manifest_key = ? LIMIT 1`);
    const now = Date.now();

    const run = db.transaction(() => {
        for (let i = 0; i < hexFiles.length; i++) {
            if (i % 100 === 0 || i === hexFiles.length - 1) {
                console.log(`[DB] Migrating... ${i + 1}/${hexFiles.length}`);
            }
            const key = Buffer.from(hexFiles[i], 'hex').toString('utf-8');
            // Never overwrite an existing live SQLite DB (raw kv row or chunked
            // manifest) when .migrated_to_sqlite is missing after an import.
            if (key === DB_BLOB_KEY && (hasKvRow.get(key) || hasManifest.get(key))) {
                continue;
            }
            const value = fs.readFileSync(path.join(savePath, hexFiles[i]));
            // Route the DB blob through chunking so an oversized legacy
            // database.bin migrates instead of hitting the BLOB bind limit.
            if (key === DB_BLOB_KEY) chunkStore.putValue(key, value);
            else insert.run(key, value, now);
        }
        markSaveMigrationCompleted(new Date(now).toISOString());
    });
    run();

    try {
        fs.writeFileSync(migrationMarker, new Date().toISOString(), 'utf-8');
        console.log(`[DB] Migration complete. ${hexFiles.length} files preserved in /save/.`);
        console.log(`[DB] To free disk space, remove migrated files via Settings > Clean Up Save Folder.`);
    } catch (err) {
        console.warn(`[DB] Migration complete, but failed to write migration marker at ${migrationMarker}: ${err?.message || err}`);
    }
}

// Chunk-aware store for the full DB blob. The blob is split into
// content-addressed chunks so a small change rewrites only the chunks that
// changed (dedup) and no single value hits the SQLite BLOB limit. Scoped to the
// DB blob: assets are already one row each, so chunking them would add overhead
// with no benefit. Creates its own chunks/manifest tables (kv stays as-is).
// Built before migrateFromSaveDir so legacy blob migration can chunk too.
const DB_BLOB_KEY = 'database/database.bin';
const chunkThreshold = process.env.POCKETRISU_CHUNK_THRESHOLD
    ? Number(process.env.POCKETRISU_CHUNK_THRESHOLD)
    : undefined;
function parseChunkGcBatchSize(raw) {
    if (raw == null || raw === '') return undefined;
    const n = Number(raw);
    if (!Number.isFinite(n) || n < 1) return undefined;
    return Math.min(1024, Math.max(1, Math.floor(n)));
}
const chunkGcBatchSize = parseChunkGcBatchSize(process.env.POCKETRISU_CHUNK_GC_BATCH_SIZE);
const chunkStore = createChunkStore(db, {
    threshold: chunkThreshold,
    gcChunkBatchSize: chunkGcBatchSize,
});

migrateFromSaveDir();

// ─── KV operations ────────────────────────────────────────────────────────────
// kv reads/writes for the DB blob route through chunkStore (get/put/size/copy);
// the statements below serve the remaining direct-row keys.
const stmtKvSet    = db.prepare(`INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)`);
const stmtKvDel    = db.prepare(`DELETE FROM kv WHERE key = ?`);
const stmtKvList   = db.prepare(`SELECT key FROM kv`);
const stmtKvPrefix = db.prepare(`SELECT key FROM kv WHERE key LIKE ? ESCAPE '\\'`);
const stmtKvPrefixSizes = db.prepare(`SELECT key, LENGTH(value) as size FROM kv WHERE key LIKE ? ESCAPE '\\'`);
const stmtKvDelPrefix = db.prepare(`DELETE FROM kv WHERE key LIKE ? ESCAPE '\\'`);
// Prefix lookups as a key range. LIKE is case-insensitive while the PRIMARY KEY
// index is BINARY, so SQLite never used the index for the LIKE forms above and
// every prefix lookup scanned the whole table — tens of seconds on a large save
// on slow storage (#102). Keys are written with exact case, so the range is
// also the intended match.
const stmtKvRange = db.prepare(`SELECT key FROM kv WHERE key >= ? AND key < ?`);
const stmtKvRangeSizes = db.prepare(`SELECT key, LENGTH(value) as size FROM kv WHERE key >= ? AND key < ?`);
const stmtKvDelRange = db.prepare(`DELETE FROM kv WHERE key >= ? AND key < ?`);
const stmtKvUpdatedAt = db.prepare(`SELECT updated_at FROM kv WHERE key = ?`);

function kvGet(key) {
    // Reassembles chunked values; returns raw value for everything else.
    return chunkStore.getValue(key);
}

// Deactivated-character payloads (server.cjs character archive) hold a whole
// character with its chats inline, so they share the DB blob's size profile
// and must never hit the single-BLOB ceiling either.
const ARCHIVE_CHUNKED_PREFIX = 'archive/';

function kvSet(key, value) {
    // The DB blob and archive payloads are chunked; all other keys keep the
    // exact prior path.
    if (key === DB_BLOB_KEY || key.startsWith(ARCHIVE_CHUNKED_PREFIX)) {
        chunkStore.putValue(key, value);
    } else {
        stmtKvSet.run(key, value, Date.now());
    }
}

function kvDel(key) {
    // Route through the chunk store so a chunked key (the DB blob or a chunked
    // snapshot, e.g. a rotated dbbackup-*) also drops its manifest — otherwise
    // its chunks stay referenced and GC can never reclaim them. For non-chunked
    // keys the manifest delete is a no-op, so this is safe and atomic for all.
    chunkStore.dropValue(key);
}

function kvSize(key) {
    // Logical (reassembled) size for chunked values; raw length otherwise.
    return chunkStore.sizeValue(key);
}

function kvGetUpdatedAt(key) {
    const row = stmtKvUpdatedAt.get(key);
    return row ? row.updated_at : null;
}

function kvCopyValue(srcKey, dstKey) {
    // Chunked src copies only its manifest (chunks stay shared); raw src copies
    // the value. Used for snapshots — keeps them near-free and byte-identical.
    chunkStore.snapshotValue(srcKey, dstKey);
}

// [prefix, upper) covering exactly the keys that start with `prefix`: the upper
// bound bumps the last character. Only for a printable-ASCII last character,
// where bumping it cannot cross a UTF-8 encoding boundary; other prefixes keep
// the LIKE path. Every prefix the server uses ends in ASCII.
function prefixRange(prefix) {
    const last = prefix.charCodeAt(prefix.length - 1);
    if (!(last >= 0x20 && last <= 0x7e)) return null;
    return [prefix, prefix.slice(0, -1) + String.fromCharCode(last + 1)];
}

function likePrefix(prefix) {
    return `${prefix.replace(/[\\%_]/g, '\\$&')}%`;
}

function kvDelPrefix(prefix) {
    const range = prefixRange(prefix);
    if (range) stmtKvDelRange.run(...range);
    else stmtKvDelPrefix.run(likePrefix(prefix));
}

function kvList(prefix) {
    if (prefix) {
        const range = prefixRange(prefix);
        const rows = range ? stmtKvRange.all(...range) : stmtKvPrefix.all(likePrefix(prefix));
        return rows.map(r => r.key);
    }
    return stmtKvList.all().map(r => r.key);
}

function kvListWithSizes(prefix) {
    const range = prefixRange(prefix);
    const rows = range ? stmtKvRangeSizes.all(...range) : stmtKvPrefixSizes.all(likePrefix(prefix));
    return rows.map(r => ({ key: r.key, size: r.size }));
}

function checkpointWal(mode = 'TRUNCATE') {
    return db.pragma(`wal_checkpoint(${mode})`);
}

// Reclaim chunks no longer referenced by any manifest (live blob + snapshots).
// Returns the number deleted. Caller should run it serialized with saves (e.g.
// inside the storage queue) and before VACUUM so freed pages get compacted.
function gcChunks() {
    return chunkStore.gc();
}

// Incremental PK-cursor chunk GC for manual cleanup without VACUUM.
function beginChunkGc() {
    return chunkStore.beginChunkGc();
}

function gcChunkBatch(cursor, opts) {
    return chunkStore.gcChunkBatch(cursor, opts);
}

// Bytes the next gc() would reclaim (true orphans + chunks held only by stale
// manifests). Drives the Optimize button so self-healable leaks can be cleared.
function reclaimableChunkBytes() {
    return chunkStore.reclaimableBytes();
}

// Whether the live DB blob is actually stored chunked right now (marker-backed),
// not merely that a manifest row exists.
function isDbBlobChunked() {
    return chunkStore.isChunkedKey(DB_BLOB_KEY);
}

// Marginal disk cost of a snapshot key vs the live DB blob (chunks it uniquely
// keeps alive). Use this to size snapshots for the disk limit — kvSize/LENGTH
// would report a chunked snapshot's shared logical size and over-trim.
function snapshotFootprint(key) {
    return chunkStore.snapshotCost(key, DB_BLOB_KEY);
}

function clearEntities() {
    // Entity tables may still exist from previous versions — clear them during backup import
    try {
        db.exec(`DELETE FROM characters; DELETE FROM chats; DELETE FROM settings; DELETE FROM presets; DELETE FROM modules`);
    } catch {
        // Tables may not exist — ignore
    }
}

module.exports = {
    db,
    // KV
    kvGet, kvSet, kvDel, kvList, kvDelPrefix, kvListWithSizes, kvSize, kvGetUpdatedAt, kvCopyValue,
    clearEntities,
    isSaveMigrationCompleted,
    markSaveMigrationCompleted,
    checkpointWal,
    gcChunks,
    beginChunkGc,
    gcChunkBatch,
    reclaimableChunkBytes,
    isDbBlobChunked,
    snapshotFootprint,
};
