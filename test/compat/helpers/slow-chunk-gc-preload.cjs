// Test-only timing barrier, loaded into the server via NODE_OPTIONS=--require.
// While a `chunk-gc-hold` file exists in the server's cwd, after the first
// chunk-phase batch commits, writes `chunk-gc-entered` and defers the very next
// setImmediate (the between-batch event-loop yield outside the storage queue)
// asynchronously until `chunk-gc-release` appears (or a 5s safety cap elapses).
const path = require('node:path');
const fs = require('node:fs');
const dbMod = require('../../../server/node/db.cjs');

const origGcChunkBatch = dbMod.gcChunkBatch;
const origSetImmediate = global.setImmediate;
let armNextYield = false;

global.setImmediate = function wrappedSetImmediate(fn, ...args) {
    if (!armNextYield) {
        return origSetImmediate.call(this, fn, ...args);
    }
    armNextYield = false;
    const cwd = process.cwd();
    const releasePath = path.join(cwd, 'chunk-gc-release');
    const deadline = Date.now() + 5000;
    const wait = () => {
        if (fs.existsSync(releasePath) || Date.now() >= deadline) {
            origSetImmediate(fn, ...args);
        } else {
            setTimeout(wait, 10);
        }
    };
    setTimeout(wait, 10);
};

dbMod.gcChunkBatch = function wrappedGcChunkBatch(cursor, opts) {
    const result = origGcChunkBatch(cursor, opts);
    const cwd = process.cwd();
    const holdPath = path.join(cwd, 'chunk-gc-hold');
    if (
        cursor && cursor.phase === 'chunks' &&
        result && result.cursor && result.cursor.phase !== 'done' &&
        fs.existsSync(holdPath)
    ) {
        try { fs.unlinkSync(holdPath); } catch {}
        fs.writeFileSync(path.join(cwd, 'chunk-gc-entered'), '');
        armNextYield = true;
    }
    return result;
};
