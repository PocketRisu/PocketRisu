// Test-only fault injection, loaded into the server via NODE_OPTIONS=--require.
//
// Modes (controlled by flag files in the server's cwd):
// - `fail-inlay-ebusy`: renaming the old inlay directory aside always throws
//   EBUSY, and the copy-then-clear fallback fails its first three rm attempts
//   (the retry loop inside the importer). The rollback's own rm (fourth) clears
//   so rename-back restores the old assets, and a retry without the flag works.
// - `fail-inlay-ebusy-persistent`: renaming aside always throws EBUSY, and
//   EVERY rm on the old inlay directory (including the rollback's fourth rm)
//   deletes unlocked entries (everything except `locked.png`) and throws EBUSY.
//   This exercises partial deletion + rollbackInlaySwap's fs.cp fallback.
// - `fail-inlay-cp-ebusy`: makes the rollback fs.cp(backupInlayDir, inlayDir)
//   throw EBUSY so tests can confirm backupInlayDir is preserved safely.
// - `crash-after-inlay-marker`: exits immediately after writing
//   `.migrated_to_fs` (inside `save/inlays_import_*/next/` or `save/inlays/`,
//   before SQLite commits).
// - `crash-between-renames`: exits immediately after renaming `save/inlays` to
//   `save/inlays_import_*/previous` (before moving `next` into place).
// - `crash-before-commit`: exits immediately after renaming `next` to
//   `save/inlays` (before SQLite commits).
// - `crash-after-commit`: exits immediately after SQLite commits (at
//   `sessionLock.revokeAll()`).
// - `crash-before-backup-rm`: exits immediately before removing
//   `save/inlays_import_*` (after SQLite commits).
// - `pause-after-inlay-marker`: writes `inlay-marker-written` and waits right
//   after writing `.migrated_to_fs` until the flag file is removed.
// - `pause-export`: writes `export-reading-inlay` and waits while reading
//   `shared.png` until the flag file is removed.
// - `fail-migration-marker-write`: throws EACCES when writing
//   `save/.migrated_to_sqlite` (after all data is committed and installed).
const path = require('node:path');
const fs = require('node:fs');
const fsp = require('node:fs/promises');
const session = require('../../../server/node/session-lock.cjs');

const SAVE_DIR = path.join(process.cwd(), 'save');
const INLAY_DIR = path.join(SAVE_DIR, 'inlays');
const BACKUP_INLAY_DIR = path.join(SAVE_DIR, 'inlays_import_backup');
const SQLITE_MARKER_PATH = path.join(SAVE_DIR, '.migrated_to_sqlite');
// The clear-retry loop inside the importer attempts rm at most three times;
// every armed rm within that window throws, the rollback's rm (fourth) does not.
const ARMED_RM_ATTEMPTS = 3;
let armedRmCount = 0;

function flagExists(name) {
    return fs.existsSync(path.join(process.cwd(), name));
}

function armed() {
    return flagExists('fail-inlay-ebusy');
}

function persistentArmed() {
    return flagExists('fail-inlay-ebusy-persistent');
}

function cpRestoreFailArmed() {
    return flagExists('fail-inlay-cp-ebusy');
}

function isOldInlayDir(target) {
    return typeof target === 'string' && path.resolve(target) === INLAY_DIR;
}

function isBackupInlayDir(target) {
    if (typeof target !== 'string') return false;
    const resolved = path.resolve(target);
    return resolved === BACKUP_INLAY_DIR
        || (path.dirname(resolved) === SAVE_DIR && path.basename(resolved).startsWith('inlays_import_'));
}

function isInlayMigrationMarker(target) {
    if (typeof target !== 'string') return false;
    const resolved = path.resolve(target);
    return path.basename(resolved) === '.migrated_to_fs' && resolved.startsWith(SAVE_DIR + path.sep);
}

function isSqliteMigrationMarker(target) {
    return typeof target === 'string' && path.resolve(target) === SQLITE_MARKER_PATH;
}

function ebusy(syscall = 'rm') {
    return Object.assign(
        new Error(`EBUSY: resource busy or locked, ${syscall} '${INLAY_DIR}'`),
        { code: 'EBUSY', errno: -4060, syscall },
    );
}

function deleteUnlockedEntriesSync() {
    if (!fs.existsSync(INLAY_DIR)) return;
    let deletedAny = false;
    for (const entry of fs.readdirSync(INLAY_DIR)) {
        if (entry === 'locked.png') continue;
        originalRmSync(path.join(INLAY_DIR, entry), { recursive: true, force: true });
        deletedAny = true;
    }
    if (deletedAny) {
        fs.writeFileSync(path.join(process.cwd(), 'partial-delete-occurred'), '1', 'utf-8');
    }
}

function shouldFailRm(target) {
    if (!isOldInlayDir(target)) return false;
    if (persistentArmed()) {
        deleteUnlockedEntriesSync();
        return true;
    }
    if (!armed()) return false;
    armedRmCount += 1;
    return armedRmCount <= ARMED_RM_ATTEMPTS;
}

const originalRm = fsp.rm;
fsp.rm = async function wrappedRm(target, ...rest) {
    if (flagExists('crash-before-backup-rm') && isBackupInlayDir(target) && fs.existsSync(target)) {
        process.exit(99);
    }
    if (shouldFailRm(target)) throw ebusy('rm');
    return originalRm(target, ...rest);
};

const originalWriteFile = fsp.writeFile;
fsp.writeFile = async function wrappedWriteFile(target, ...rest) {
    const result = await originalWriteFile(target, ...rest);
    if (isInlayMigrationMarker(target)) {
        if (flagExists('crash-after-inlay-marker')) {
            process.exit(99);
        }
        if (flagExists('pause-after-inlay-marker')) {
            originalWriteFileSync(path.join(process.cwd(), 'inlay-marker-written'), '1', 'utf-8');
            while (flagExists('pause-after-inlay-marker')) {
                await new Promise((resolve) => setTimeout(resolve, 10));
            }
        }
    }
    return result;
};

const originalReadFile = fsp.readFile;
fsp.readFile = async function wrappedReadFile(target, ...rest) {
    if (typeof target === 'string' && path.basename(target) === 'shared.png' && flagExists('pause-export')) {
        originalWriteFileSync(path.join(process.cwd(), 'export-reading-inlay'), '1', 'utf-8');
        while (flagExists('pause-export')) {
            await new Promise((resolve) => setTimeout(resolve, 10));
        }
    }
    return originalReadFile(target, ...rest);
};

const originalCreateSessionLock = session.createSessionLock;
session.createSessionLock = function wrappedCreateSessionLock(...args) {
    const lock = originalCreateSessionLock(...args);
    const originalRevokeAll = lock.revokeAll;
    lock.revokeAll = () => {
        if (flagExists('crash-after-commit')) {
            process.exit(99);
        }
        return originalRevokeAll();
    };
    return lock;
};

const originalWriteFileSync = fs.writeFileSync;
fs.writeFileSync = function wrappedWriteFileSync(target, ...rest) {
    if (flagExists('fail-migration-marker-write') && isSqliteMigrationMarker(target)) {
        throw Object.assign(
            new Error(`EACCES: permission denied, open '${target}'`),
            { code: 'EACCES', syscall: 'open', path: target },
        );
    }
    return originalWriteFileSync(target, ...rest);
};

const originalRmSync = fs.rmSync;
fs.rmSync = function wrappedRmSync(target, ...rest) {
    if (shouldFailRm(target)) throw ebusy('rm');
    return originalRmSync(target, ...rest);
};

// Renaming the old inlay directory aside is the other way the import "removes"
// it; when that is busy too, the copy-then-clear fallback must fail the same
// way and trigger the rollback. The rollback restores the directory by
// renaming the parked copy BACK, so only the from-side is injected.
const originalRename = fsp.rename;
fsp.rename = async function wrappedRename(from, to, ...rest) {
    if ((armed() || persistentArmed()) && isOldInlayDir(from)) throw ebusy('rename');
    return originalRename(from, to, ...rest);
};

const originalRenameSync = fs.renameSync;
fs.renameSync = function wrappedRenameSync(from, to, ...rest) {
    if ((armed() || persistentArmed()) && isOldInlayDir(from)) throw ebusy('rename');
    const result = originalRenameSync(from, to, ...rest);
    const movingOld = typeof to === 'string' && path.basename(to) === 'previous';
    const installing = typeof from === 'string' && path.basename(from) === 'next';
    if (movingOld && flagExists('crash-between-renames')) {
        process.exit(99);
    }
    if (installing && flagExists('crash-before-commit')) {
        process.exit(99);
    }
    return result;
};

const originalCp = fsp.cp;
fsp.cp = async function wrappedCp(from, to, ...rest) {
    if (isBackupInlayDir(from) && isOldInlayDir(to)) {
        fs.writeFileSync(path.join(process.cwd(), 'inlay-cp-restore-called'), '1', 'utf-8');
        if (cpRestoreFailArmed()) throw ebusy('cp');
    }
    return originalCp(from, to, ...rest);
};