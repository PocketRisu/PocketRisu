// Test-only fault injection, loaded into the server via NODE_OPTIONS=--require.
// While a `fail-inlay-ebusy` file exists in the server's cwd, the import's
// post-commit file phase hits EBUSY the way the maintainer simulated it:
// renaming the old inlay directory aside always throws, and the copy-then-clear
// fallback fails its first three rm attempts (the retry loop inside the
// importer). The rollback's own rm/rename of the old directory must still
// succeed — it is the fourth rm — so the swap can restore the old assets, and
// a retry without the flag has to succeed.
const path = require('node:path');
const fs = require('node:fs');
const fsp = require('node:fs/promises');

const INLAY_DIR = path.join(process.cwd(), 'save', 'inlays');
// The clear-retry loop inside the importer attempts rm at most three times;
// every armed rm within that window throws, the rollback's rm (fourth) does not.
const ARMED_RM_ATTEMPTS = 3;
let armedRmCount = 0;

function armed() {
    return fs.existsSync(path.join(process.cwd(), 'fail-inlay-ebusy'));
}

function isOldInlayDir(target) {
    return typeof target === 'string' && path.resolve(target) === INLAY_DIR;
}

function ebusy() {
    return Object.assign(
        new Error(`EBUSY: resource busy or locked, rm '${INLAY_DIR}'`),
        { code: 'EBUSY', errno: -4060, syscall: 'rm' },
    );
}

function shouldFailRm(target) {
    if (!armed() || !isOldInlayDir(target)) return false;
    armedRmCount += 1;
    return armedRmCount <= ARMED_RM_ATTEMPTS;
}

const originalRm = fsp.rm;
fsp.rm = async function wrappedRm(target, ...rest) {
    if (shouldFailRm(target)) throw ebusy();
    return originalRm(target, ...rest);
};

const originalRmSync = fs.rmSync;
fs.rmSync = function wrappedRmSync(target, ...rest) {
    if (shouldFailRm(target)) throw ebusy();
    return originalRmSync(target, ...rest);
};

// Renaming the old inlay directory aside is the other way the import "removes"
// it; when that is busy too, the copy-then-clear fallback must fail the same
// way and trigger the rollback. The rollback restores the directory by
// renaming the parked copy BACK, so only the from-side is injected.
const originalRename = fsp.rename;
fsp.rename = async function wrappedRename(from, to, ...rest) {
    if (armed() && isOldInlayDir(from)) throw ebusy();
    return originalRename(from, to, ...rest);
};

const originalRenameSync = fs.renameSync;
fs.renameSync = function wrappedRenameSync(from, to, ...rest) {
    if (armed() && isOldInlayDir(from)) throw ebusy();
    return originalRenameSync(from, to, ...rest);
};