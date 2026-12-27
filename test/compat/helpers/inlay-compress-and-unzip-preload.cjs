// Test-only timing & unzip instrumentation, loaded via NODE_OPTIONS=--require.
// 1. Tracks total bytes emitted by fflate.UnzipInflate / fflate.UnzipPassThrough
//    into `<cwd>/unzip-decompressed-bytes` so zip-bomb tests can prove
//    decompression stops near maxUnzippedBytes instead of inflating the full archive.
// 2. When `<cwd>/pause-inlay-compress` exists, pauses the first inlay `.png`
//    read inside `/api/inlays/compress`, writes `<cwd>/compress-loop-entered`,
//    and waits until `<cwd>/compress-release` appears so the test can flip
//    `importInProgress` mid-loop deterministically.
const path = require('node:path');
const fs = require('node:fs');
const fsp = require('node:fs/promises');
const fflate = require('fflate');

function recordDecompressed(byteLen) {
    const filePath = path.join(process.cwd(), 'unzip-decompressed-bytes');
    let current = 0;
    try {
        current = Number(fs.readFileSync(filePath, 'utf-8')) || 0;
    } catch {
        current = 0;
    }
    fs.writeFileSync(filePath, String(current + byteLen), 'utf-8');
}

function wrapDecoderProto(proto) {
    const origPush = proto.push;
    proto.push = function wrappedPush(data, final) {
        if (!this.__risuTracked && typeof this.ondata === 'function') {
            this.__risuTracked = true;
            const origOnData = this.ondata;
            this.ondata = (err, out, fin) => {
                if (!err && out && out.length > 0) {
                    recordDecompressed(out.length);
                }
                return origOnData(err, out, fin);
            };
        }
        return origPush.call(this, data, final);
    };
}

wrapDecoderProto(fflate.UnzipInflate.prototype);
wrapDecoderProto(fflate.UnzipPassThrough.prototype);

let pausedOnce = false;
const originalReadFile = fsp.readFile;
fsp.readFile = async function wrappedReadFile(file, ...rest) {
    const fileStr = typeof file === 'string' ? file : '';
    if (
        !pausedOnce &&
        fileStr.endsWith('.png') &&
        fileStr.includes(`${path.sep}inlays${path.sep}`) &&
        fs.existsSync(path.join(process.cwd(), 'pause-inlay-compress'))
    ) {
        pausedOnce = true;
        fs.writeFileSync(path.join(process.cwd(), 'compress-loop-entered'), '', 'utf-8');
        const releasePath = path.join(process.cwd(), 'compress-release');
        const deadline = Date.now() + 8000;
        while (!fs.existsSync(releasePath) && Date.now() < deadline) {
            await new Promise((resolve) => setTimeout(resolve, 20));
        }
    }
    return originalReadFile.call(this, file, ...rest);
};
