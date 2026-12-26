// Only loaded into the isolated compatibility-test server via NODE_OPTIONS.
// The flag is outside save/ so booting a copy exercises real recovery.
const path = require('node:path');
const fs = require('node:fs');
const fsp = require('node:fs/promises');
const { db } = require('../../../server/node/db.cjs');
const session = require('../../../server/node/session-lock.cjs');

function fault() {
    const file = path.join(process.cwd(), 'fail-import-swap');
    try {
        return fs.readFileSync(file, 'utf8') || 'marker';
    } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        return null;
    }
}

async function pause(action, ready) {
    fs.writeFileSync(ready, '');
    while (fault() === action) await new Promise(resolve => setTimeout(resolve, 10));
}

const write = fsp.writeFile;
fsp.writeFile = async (file, ...rest) => {
    if (typeof file === 'string' && file.endsWith('.migrated_to_fs')) {
        if (fault() === 'marker') throw new Error('injected inlay swap failure');
        if (fault() === 'pause-import') {
            await pause('pause-import', 'import-prepared');
            await write(file, ...rest);
            // The import enqueues its commit in the promise continuation.
            setImmediate(() => fs.writeFileSync('import-queued', ''));
            return;
        }
    }
    const base = typeof file === 'string' ? path.basename(file) : '';
    if (base === 'slow.meta.json' || base.startsWith('slow.meta.json.')) {
        fs.writeFileSync('write-in-queue', '');
        while (fs.existsSync('hold-write')) await new Promise(resolve => setTimeout(resolve, 10));
    }
    return write(file, ...rest);
};

const read = fsp.readFile;
fsp.readFile = async (file, ...rest) => {
    if (typeof file === 'string' && path.basename(file) === 'picture.png' && fault() === 'pause-export') {
        await pause('pause-export', 'export-reading-inlay');
    }
    return read(file, ...rest);
};

const stat = fsp.stat;
fsp.stat = async (file, ...rest) => {
    if (typeof file === 'string' && path.basename(file) === 'picture.png' && fault() === 'pause-scan') {
        await pause('pause-scan', 'export-scanning');
    }
    return stat(file, ...rest);
};

const rename = fs.renameSync;
fs.renameSync = (from, to) => {
    const action = fault();
    const movingOld = path.basename(to) === 'previous';
    const installing = path.basename(from) === 'next';
    if ((movingOld && action === 'move-old') || (installing && action === 'install')
        || (action === 'rollback' && (installing || path.basename(from) === 'previous'))) {
        throw new Error('injected rename failure');
    }
    const result = rename(from, to);
    if ((movingOld && action === 'stop-between-renames') || (installing && action === 'stop-before-commit')) {
        process.kill(process.pid, 'SIGKILL');
    }
    if (installing && action === 'commit') {
        // Fail the actual SQLite COMMIT, after both renames have succeeded.
        db.exec(`CREATE TEMP TABLE parent (id INTEGER PRIMARY KEY);
                 CREATE TEMP TABLE child (id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
                 INSERT INTO child VALUES (1)`);
    }
    return result;
};

const createLock = session.createSessionLock;
session.createSessionLock = (...args) => {
    const lock = createLock(...args);
    const whenIdle = lock.whenIdle;
    lock.whenIdle = (...args) => {
        if (fault() === 'pause-import') fs.writeFileSync('boot-waiting', '');
        return whenIdle(...args);
    };
    const revoke = lock.revokeAll;
    lock.revokeAll = () => {
        if (fault() === 'stop-after-commit') process.kill(process.pid, 'SIGKILL');
        revoke();
    };
    return lock;
};

const remove = fsp.rm;
fsp.rm = async (dir, options) => {
    if (typeof dir === 'string' && path.basename(dir).startsWith('inlays_import_') && fault() === 'cleanup') {
        throw new Error('injected cleanup failure');
    }
    return remove(dir, options);
};
