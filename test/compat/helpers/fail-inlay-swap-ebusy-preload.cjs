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
const path = require('node:path');
const fs = require('node:fs');
const fsp = require('node:fs/promises');

const INLAY_DIR = path.join(process.cwd(), 'save', 'inlays');
const BACKUP_INLAY_DIR = path.join(process.cwd(), 'save', 'inlays_import_backup');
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
    return typeof target === 'string' && path.resolve(target) === BACKUP_INLAY_DIR;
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
    if (shouldFailRm(target)) throw ebusy('rm');
    return originalRm(target, ...rest);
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
    return originalRenameSync(from, to, ...rest);
};

const originalCp = fsp.cp;
fsp.cp = async function wrappedCp(from, to, ...rest) {
    if (isBackupInlayDir(from) && isOldInlayDir(to)) {
        fs.writeFileSync(path.join(process.cwd(), 'inlay-cp-restore-called'), '1', 'utf-8');
        if (cpRestoreFailArmed()) throw ebusy('cp');
    }
    return originalCp(from, to, ...rest);
};