'use strict';

const { randomUUID } = require('node:crypto');
const { lstatSync, readFileSync, renameSync } = require('node:fs');
const fs = require('node:fs/promises');
const path = require('node:path');

// SQLite is the authority after a crash. A pending row owns exactly one
// private directory. The install stamp commits with database.bin, never
// separately. Nothing in the uploaded backup can set it through the KV API.
function createInlayRestore({ db, inlayDir, logger }) {
    const saveDir = path.dirname(inlayDir);
    const legacyBackup = path.join(saveDir, 'inlays_import_backup');
    const legacyWarning = 'An earlier restore left save/inlays_import_backup. Preserve it and check the inlays before retrying.';
    const marker = '.migrated_to_fs';
    db.exec(`CREATE TABLE IF NOT EXISTS backup_import_inlays (
        slot INTEGER PRIMARY KEY CHECK (slot = 1), id TEXT NOT NULL, installed TEXT
    )`);
    const pending = db.prepare('SELECT id, installed FROM backup_import_inlays WHERE slot = 1');
    let blocked = false;

    function dirs(id) {
        if (!/^[0-9a-f-]{36}$/.test(id)) throw new Error('Invalid inlay restore record');
        const root = path.join(saveDir, 'inlays_import_' + id);
        return { root, staging: path.join(root, 'next'), previous: path.join(root, 'previous') };
    }

    function directoryExists(dir) {
        const stat = lstatSync(dir, { throwIfNoEntry: false });
        if (!stat) return false;
        if (!stat.isDirectory()) throw new Error(`Cannot safely replace a linked or invalid inlay directory: save/${path.relative(saveDir, dir)}`);
        return true;
    }

    // Called without yielding, before any queued request can see a half swap.
    // Each step may itself be interrupted and repeated on the next boot.
    function reconcile({ id, installed }) {
        const { root, staging, previous } = dirs(id);
        directoryExists(root);
        const hasLive = directoryExists(inlayDir);
        if (installed !== null) {
            if (!hasLive || readFileSync(path.join(inlayDir, marker), 'utf8') !== installed) {
                throw new Error('Cannot verify installed inlays. Preserving the previous directory.');
            }
        } else if (directoryExists(previous)) {
            if (hasLive) {
                if (directoryExists(staging)) throw new Error('Ambiguous inlay restore directories');
                renameSync(inlayDir, staging);
            }
            renameSync(previous, inlayDir);
        } else if (!hasLive) {
            throw new Error('Missing original inlay directory during recovery');
        }
    }

    // Keep the row until cleanup finishes. A busy file (e.g. on Windows)
    // should not turn a committed import into a reported failure.
    async function cleanup(id) {
        if (blocked) return;
        try {
            await fs.rm(dirs(id).root, { recursive: true, force: true });
            db.prepare('DELETE FROM backup_import_inlays WHERE id = ?').run(id);
        } catch (error) {
            logger.warn('[Backup Import] Inlay cleanup deferred:', error);
        }
    }

    async function recover(onCommitted) {
        const row = pending.get();
        if (!row) {
            if (lstatSync(legacyBackup, { throwIfNoEntry: false })) {
                // Do not let the migration create an empty live directory
                // over a missing one left by an older, untracked swap.
                if (!directoryExists(inlayDir)) throw new Error(legacyWarning);
                logger.warn('[Backup Import]', legacyWarning);
            }
            return;
        }
        reconcile(row);
        if (row.installed !== null) onCommitted();
        await cleanup(row.id);
    }

    function checkReady() {
        // Older builds did not record which DB belonged to this folder.
        // A failed retry must never remove the only copy of the old inlays.
        if (lstatSync(legacyBackup, { throwIfNoEntry: false })) {
            throw new Error(legacyWarning);
        }
        if (!directoryExists(inlayDir)) throw new Error('Missing inlay directory');
        if (pending.get()) throw new Error('Inlay restore cleanup is pending. Restart the server before retrying.');
    }

    async function begin() {
        checkReady();
        const id = randomUUID();
        const { root, staging, previous } = dirs(id);
        // Only take ownership after mkdir succeeds. A name collision must
        // never make an existing directory eligible for recursive cleanup.
        await fs.mkdir(root);
        try {
            db.prepare('INSERT INTO backup_import_inlays (slot, id) VALUES (1, ?)').run(id);
            await fs.mkdir(staging);
        } catch (error) {
            await cleanup(id);
            throw error;
        }

        async function prepare() {
            const stamp = new Date().toISOString();
            await fs.writeFile(path.join(staging, marker), stamp, 'utf8');
            return stamp;
        }

        function commit(stamp, replaceDatabase) {
            if (!directoryExists(inlayDir)) throw new Error('Missing inlay directory');
            try {
                db.transaction(() => {
                    replaceDatabase();
                    // A best-effort legacy SQL cleanup can swallow an error
                    // which automatically rolled back the whole transaction.
                    if (!db.inTransaction) throw new Error('SQLite rolled back the backup import');
                    const result = db.prepare('UPDATE backup_import_inlays SET installed = ? WHERE id = ?').run(stamp, id);
                    if (result.changes !== 1) throw new Error('Missing inlay restore record');
                    // Only the two renames run inside the transaction. The
                    // upload, marker write and recursive cleanup stay outside.
                    renameSync(inlayDir, previous);
                    renameSync(staging, inlayDir);
                })();
            } catch (error) {
                try {
                    if (db.inTransaction) throw new Error('SQLite rollback did not finish');
                    const row = pending.get();
                    if (row?.id !== id) throw new Error('Inlay restore record changed during import');
                    reconcile(row);
                    if (row.installed !== null) return; // COMMIT actually landed
                } catch (recoveryError) {
                    blocked = true;
                    logger.error('[Backup Import] Cannot restore inlays. Restart required:', recoveryError);
                    throw new Error('Inlay recovery is incomplete. Preserve the save folder and restart the server.', { cause: recoveryError });
                }
                throw error;
            }
        }

        return { staging, prepare, commit, cleanup: () => cleanup(id) };
    }

    return { begin, checkReady, recover, isBlocked: () => blocked };
}

module.exports = { createInlayRestore };
