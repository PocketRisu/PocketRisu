/**
 * Portable updater — runs with the bundled bin/node, no npm dependencies.
 * Downloads the latest portable zip/tar.gz from GitHub Releases,
 * replaces app files while preserving save/.
 * On Windows, bundled Node (bin/) is staged and copied by update.bat
 * after this process exits, to avoid self-replacement file locks.
 */

const https = require('https');
const http = require('http');
const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const { execFileSync } = require('child_process');

const REPO = 'PocketRisu/PocketRisu';
const ROOT = path.resolve(__dirname, '..');

const isWin = process.platform === 'win32';
// Top-level entries the installed release shipped, written after each update.
// Entries not in (new package ∪ this manifest) are treated as user files and
// never touched. Absent on installs that predate the manifest — first update
// then manages only what the new package contains.
const MANIFEST_NAME = '.installed-manifest';
const REQUIRED_ENTRIES = ['dist', 'server', 'package.json'];
const REQUIRED_DIST_FILES = ['index.html'];
const REQUIRED_WIN_ENTRIES = ['bin'];
const MANAGED_BACKUP_PATH_ROOTS = new Set(['server', 'dist', 'scripts', 'bin', 'node_modules', '.update-tmp']);

function log(msg) { process.stdout.write(`[updater] ${msg}\n`); }
function error(msg) { process.stderr.write(`[ERROR] ${msg}\n`); process.exit(1); }

function getCurrentVersion() {
    const markerPath = path.join(ROOT, '.installed-version');
    if (fs.existsSync(markerPath)) {
        return fs.readFileSync(markerPath, 'utf-8').trim();
    }
    try {
        const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, 'package.json'), 'utf-8'));
        return 'v' + pkg.version;
    } catch {
        return 'unknown';
    }
}

// If the user moved the server-backup directory to a custom location *inside*
// ROOT (e.g. <ROOT>/data/backups), the server writes the absolute path here so
// the updater can preserve the top-level segment instead of wiping it.
// Outside-ROOT paths return null (updater never touches them anyway).
function getCustomBackupKeepEntry() {
    const markerPath = path.join(ROOT, 'save', '__backup_path');
    try {
        if (!fs.existsSync(markerPath)) return null;
        const raw = fs.readFileSync(markerPath, 'utf-8').trim();
        if (!raw) return null;
        const abs = path.resolve(raw);
        const rel = path.relative(ROOT, abs);
        if (rel.startsWith('..') || path.isAbsolute(rel)) return null;
        if (!rel) {
            error('Custom backup directory points at the PocketRisu app root. Move it to a separate folder before updating.');
        }
        const top = rel.split(path.sep)[0];
        if (MANAGED_BACKUP_PATH_ROOTS.has(top)) {
            error(`Custom backup directory is inside PocketRisu app files (${rel}). Move it to a separate folder such as data/backups before updating.`);
        }
        return top || null;
    } catch {
        return null;
    }
}

function readInstalledManifest() {
    try {
        const entries = fs.readFileSync(path.join(ROOT, MANIFEST_NAME), 'utf-8')
            .split('\n').map(s => s.trim()).filter(Boolean);
        return { exists: true, entries };
    } catch {
        return { exists: false, entries: [] };
    }
}

const MAX_REDIRECTS = 10;

function resolveRedirectUrl(location, baseUrl) {
    const nextUrl = new URL(location, baseUrl);
    if (baseUrl.startsWith('https:') && nextUrl.protocol !== 'https:') {
        throw new Error(`Refusing insecure redirect from HTTPS to ${nextUrl.protocol}`);
    }
    return nextUrl.toString();
}

function httpsGet(url, redirectCount = 0) {
    return new Promise((resolve, reject) => {
        if (redirectCount > MAX_REDIRECTS) return reject(new Error('Too many redirects'));
        const get = url.startsWith('https') ? https.get : http.get;
        get(url, { headers: { 'User-Agent': 'PocketRisu-Updater' } }, (res) => {
            if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location) {
                res.resume();
                let nextUrl;
                try { nextUrl = resolveRedirectUrl(res.headers.location, url); }
                catch (err) { return reject(err); }
                return httpsGet(nextUrl, redirectCount + 1).then(resolve, reject);
            }
            if (res.statusCode !== 200) {
                res.resume();
                return reject(new Error(`HTTP ${res.statusCode}`));
            }
            const chunks = [];
            res.on('data', (c) => chunks.push(c));
            res.on('end', () => resolve(Buffer.concat(chunks)));
            res.on('error', reject);
        }).on('error', reject);
    });
}

function downloadToFile(url, dest, redirectCount = 0) {
    return new Promise((resolve, reject) => {
        if (redirectCount > MAX_REDIRECTS) return reject(new Error('Too many redirects'));
        const get = url.startsWith('https') ? https.get : http.get;
        get(url, { headers: { 'User-Agent': 'PocketRisu-Updater' } }, (res) => {
            if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location) {
                res.resume();
                let nextUrl;
                try { nextUrl = resolveRedirectUrl(res.headers.location, url); }
                catch (err) { return reject(err); }
                return downloadToFile(nextUrl, dest, redirectCount + 1).then(resolve, reject);
            }
            if (res.statusCode !== 200) {
                res.resume();
                return reject(new Error(`HTTP ${res.statusCode}`));
            }
            const file = fs.createWriteStream(dest);
            let settled = false;
            const fail = (err) => {
                if (settled) return;
                settled = true;
                const cleanup = () => {
                    try { fs.rmSync(dest, { force: true }); } catch {}
                    reject(err);
                };
                if (file.closed) {
                    cleanup();
                } else {
                    file.once('close', cleanup);
                    file.destroy();
                }
            };
            const total = parseInt(res.headers['content-length'] || '0', 10);
            let downloaded = 0;
            res.on('data', (chunk) => {
                downloaded += chunk.length;
                if (total > 0) {
                    const pct = ((downloaded / total) * 100).toFixed(1);
                    process.stdout.write(`\r[updater] Downloading... ${pct}%  `);
                }
            });
            res.on('error', fail);
            res.on('aborted', () => fail(new Error('Download aborted')));
            file.on('error', fail);
            file.on('finish', () => { file.close(); });
            file.on('close', () => {
                if (settled) return;
                settled = true;
                process.stdout.write('\n');
                resolve();
            });
            res.pipe(file);
        }).on('error', reject);
    });
}

function getPlatformSuffix() {
    const { platform, arch } = process;
    if (platform === 'android') {
        error(`No portable update for ${platform}-${arch}. Update your Termux installation manually.`);
    }
    const os = { win32: 'win', darwin: 'macos', linux: 'linux' }[platform];
    if (!os || (arch !== 'arm64' && arch !== 'x64')) {
        error(`Unsupported portable update target: ${platform}-${arch}.`);
    }
    return `${os}-${arch}`;
}

function resolveExtractedRoot(extractedDir) {
    const entries = fs.readdirSync(extractedDir, { withFileTypes: true });
    if (entries.length === 1 && entries[0].isDirectory()) {
        return path.join(extractedDir, entries[0].name);
    }
    return extractedDir;
}

function getBundledNodeRelPath() {
    return path.join('bin', isWin ? 'node.exe' : 'node');
}

function getRequiredEntries() {
    return isWin ? [...REQUIRED_ENTRIES, ...REQUIRED_WIN_ENTRIES] : [...REQUIRED_ENTRIES];
}

function getRequiredFiles() {
    return [
        getBundledNodeRelPath(),
        path.join('server', 'node', 'server.cjs'),
        ...REQUIRED_DIST_FILES.map(file => path.join('dist', file)),
    ];
}

function isRegularFile(filePath) {
    try {
        return fs.statSync(filePath).isFile();
    } catch {
        return false;
    }
}

function hasExecutePermission(filePath) {
    if (isWin) return true;
    try {
        fs.accessSync(filePath, fs.constants.X_OK);
        return true;
    } catch {
        return false;
    }
}

const NODE_PROBE_TIMEOUT_MS = 10000;
const NODE_VERSION_RE = /^v\d+\.\d+\.\d+/;

function checkNodeRunnable(filePath) {
    if (!isRegularFile(filePath)) {
        return { ok: false, reason: 'missing or not a regular file' };
    }
    if (!hasExecutePermission(filePath)) {
        return { ok: false, reason: 'not executable' };
    }
    try {
        const output = execFileSync(filePath, ['--version'], {
            stdio: ['ignore', 'pipe', 'pipe'],
            encoding: 'utf8',
            timeout: NODE_PROBE_TIMEOUT_MS,
            windowsHide: true,
        });
        const trimmed = typeof output === 'string' ? output.trim() : '';
        if (!NODE_VERSION_RE.test(trimmed)) {
            return { ok: false, reason: 'not runnable: unexpected --version output' };
        }
        return { ok: true, reason: null };
    } catch (err) {
        const code = err && typeof err === 'object' ? err.code : '';
        const signal = err && typeof err === 'object' ? err.signal : '';
        const status = err && typeof err === 'object' ? err.status : null;
        const killed = Boolean(err && typeof err === 'object' && err.killed);
        let detail;
        if (code) {
            detail = String(code);
        } else if (killed && signal) {
            detail = `timed out (${signal})`;
        } else if (signal) {
            detail = `killed by ${signal}`;
        } else if (typeof status === 'number') {
            detail = `exit code ${status}`;
        } else {
            detail = err && err.message ? err.message : String(err);
        }
        return { ok: false, reason: `not runnable: ${detail}` };
    }
}

function isRunnableFile(filePath) {
    return checkNodeRunnable(filePath).ok;
}

const MAX_SYMLINK_HOPS = 40;

function isSameStat(a, b) {
    if (!a || !b) return false;
    if (a.ino === undefined || b.ino === undefined || a.dev === undefined || b.dev === undefined) {
        return false;
    }
    const zeroIno = typeof a.ino === 'bigint' ? 0n : 0;
    if (a.ino === zeroIno || b.ino === zeroIno) return false;
    return a.dev === b.dev && a.ino === b.ino;
}

function getRealpathFn() {
    return typeof fs.realpathSync.native === 'function' ? fs.realpathSync.native : fs.realpathSync;
}

function detectCaseInsensitive(dirPath) {
    let cur = path.resolve(dirPath);
    for (let i = 0; i < 6; i += 1) {
        const base = path.basename(cur);
        const altBase = base === base.toUpperCase() ? base.toLowerCase() : base.toUpperCase();
        if (altBase !== base) {
            try {
                return isSameStat(fs.lstatSync(cur), fs.lstatSync(path.join(path.dirname(cur), altBase)));
            } catch (err) {
                if (err && err.code === 'ENOENT') {
                    if (fs.existsSync(cur)) return false;
                } else {
                    return isWin || process.platform === 'darwin';
                }
            }
        }
        const parent = path.dirname(cur);
        if (parent === cur) break;
        cur = parent;
    }
    return isWin || process.platform === 'darwin';
}

let cachedRootCaseInsensitive = null;
function normalizePathForCompare(targetPath) {
    const resolved = path.resolve(targetPath);
    if (cachedRootCaseInsensitive === null) {
        cachedRootCaseInsensitive = isWin || detectCaseInsensitive(ROOT);
    }
    return cachedRootCaseInsensitive ? resolved.toLowerCase() : resolved;
}

function isInsideDir(candidatePath, normDir, dirPrefix) {
    const norm = normalizePathForCompare(candidatePath);
    return norm === normDir || norm.startsWith(dirPrefix);
}

function getLstatOrNull(targetPath) {
    try {
        return fs.lstatSync(targetPath);
    } catch {
        return null;
    }
}

function splitPathParts(absPath) {
    const parsed = path.parse(absPath);
    const rest = absPath.slice(parsed.root.length);
    const parts = rest ? rest.split(/[\\/]+/).filter(Boolean) : [];
    return { root: parsed.root, parts };
}

function resolveRealPathOrNull(targetPath) {
    try {
        return getRealpathFn()(targetPath);
    } catch {
        return null;
    }
}

// Walk `startPath` component-by-component following every directory and leaf
// symlink (matching OS lookup order). Returns true if any intermediate path,
// ancestor prefix, symlink target, or final resolved target touches any dir
// in `protectedDirs`, or if a symlink loop or resolution error occurs (fail
// closed so cleanup never deletes a directory a live path depends on).
function symlinkChainTouchesDir(startPath, protectedDirs) {
    const dirs = Array.isArray(protectedDirs) ? protectedDirs : [protectedDirs];
    const targets = [];
    for (const dirPath of dirs) {
        if (!dirPath) continue;
        let exists;
        try {
            exists = fs.existsSync(dirPath) || Boolean(getLstatOrNull(dirPath));
        } catch {
            return true;
        }
        if (!exists) continue;
        const realDir = resolveRealPathOrNull(dirPath);
        if (!realDir) return true;
        const normDir = normalizePathForCompare(realDir);
        const dirPrefix = normDir.endsWith(path.sep) ? normDir : normDir + path.sep;
        const stats = [getLstatOrNull(realDir), getLstatOrNull(dirPath)].filter(Boolean);
        targets.push({ normDir, dirPrefix, stats });
    }
    if (targets.length === 0) return false;

    const matchesProtected = (candidatePath, candidateStat) => {
        for (const t of targets) {
            if (isInsideDir(candidatePath, t.normDir, t.dirPrefix)) return true;
            if (candidateStat) {
                for (const ds of t.stats) {
                    if (isSameStat(candidateStat, ds)) return true;
                }
            }
        }
        return false;
    };

    const checkCandidateAndAncestors = (candidatePath) => {
        const resolved = path.resolve(candidatePath);
        const { root, parts } = splitPathParts(resolved);
        let prefix = root;
        if (matchesProtected(prefix, getLstatOrNull(prefix))) return true;
        for (const part of parts) {
            prefix = path.join(prefix, part);
            const lst = getLstatOrNull(prefix);
            if (matchesProtected(prefix, lst)) return true;
            const real = resolveRealPathOrNull(prefix);
            if (real && matchesProtected(real, getLstatOrNull(real))) return true;
        }
        return false;
    };

    const initial = path.resolve(startPath);
    if (checkCandidateAndAncestors(initial)) return true;

    const parsedInit = splitPathParts(initial);
    let current = parsedInit.root;
    const remaining = [...parsedInit.parts];
    let symlinkHops = 0;

    while (remaining.length > 0) {
        const segment = remaining.shift();
        if (segment === '.' || segment === '') continue;
        if (segment === '..') {
            current = path.dirname(current);
            if (matchesProtected(current, getLstatOrNull(current))) return true;
            continue;
        }

        const next = path.join(current, segment);
        let lst;
        try {
            lst = fs.lstatSync(next);
        } catch {
            return true;
        }

        if (matchesProtected(next, lst)) return true;

        if (lst.isSymbolicLink()) {
            symlinkHops += 1;
            if (symlinkHops > MAX_SYMLINK_HOPS) {
                return true;
            }
            let rawTarget;
            try {
                rawTarget = fs.readlinkSync(next);
            } catch {
                return true;
            }

            const directResolved = path.resolve(current, rawTarget);
            if (checkCandidateAndAncestors(directResolved)) return true;

            if (path.isAbsolute(rawTarget)) {
                const parsedTarget = splitPathParts(rawTarget);
                current = parsedTarget.root;
                remaining.unshift(...parsedTarget.parts);
            } else {
                const targetParts = rawTarget.split(/[\\/]+/).filter(Boolean);
                remaining.unshift(...targetParts);
            }
            continue;
        }

        const realNext = resolveRealPathOrNull(next);
        if (realNext && matchesProtected(realNext, getLstatOrNull(realNext))) return true;
        current = next;
    }

    const finalReal = resolveRealPathOrNull(startPath);
    if (!finalReal) return true;
    return checkCandidateAndAncestors(finalReal);
}

function resolvesInsideDir(startPath, dirPathOrPaths) {
    return symlinkChainTouchesDir(startPath, dirPathOrPaths);
}

function findMissingRequiredPaths(rootDir, { probeNode = true } = {}) {
    const missing = [];
    for (const entry of getRequiredEntries()) {
        if (!fs.existsSync(path.join(rootDir, entry))) {
            missing.push(entry);
        }
    }
    const nodeRelPath = getBundledNodeRelPath();
    for (const relPath of getRequiredFiles()) {
        const fullPath = path.join(rootDir, relPath);
        if (!isRegularFile(fullPath)) {
            missing.push(relPath);
        } else if (relPath === nodeRelPath) {
            if (probeNode) {
                const check = checkNodeRunnable(fullPath);
                if (!check.ok) {
                    missing.push(`${relPath} (${check.reason})`);
                }
            } else if (!hasExecutePermission(fullPath)) {
                missing.push(`${relPath} (not executable)`);
            }
        }
    }
    return missing;
}

function validateRequiredPaths(rootDir, context, options) {
    const missing = findMissingRequiredPaths(rootDir, options);
    if (missing.length > 0) {
        throw new Error(`${context} is missing or has invalid required path(s): ${missing.join(', ')}`);
    }
}

function validateExtractedRoot(extractedRoot) {
    validateRequiredPaths(extractedRoot, 'Downloaded package');
}

function restoreBackupIntoRoot(backupDir, overwrite = true) {
    const failed = [];
    if (!fs.existsSync(backupDir)) return { ok: true, failed };
    for (const entry of fs.readdirSync(backupDir)) {
        const src = path.join(backupDir, entry);
        const dest = path.join(ROOT, entry);
        try {
            if (overwrite && fs.existsSync(dest)) {
                fs.rmSync(dest, { recursive: true, force: true });
            }
            if (!fs.existsSync(dest)) {
                fs.renameSync(src, dest);
            } else if (overwrite) {
                throw new Error(`Destination still exists: ${dest}`);
            }
        } catch (err) {
            failed.push({ entry, error: err && err.message ? err.message : String(err) });
        }
    }
    return { ok: failed.length === 0, failed };
}

function listEntriesRecursiveSafe(dir, baseDir = dir, files = []) {
    if (!fs.existsSync(dir)) return files;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const fullPath = path.join(dir, entry.name);
        if (entry.isSymbolicLink()) {
            files.push(path.relative(baseDir, fullPath));
            continue;
        }
        if (entry.isDirectory()) {
            listEntriesRecursiveSafe(fullPath, baseDir, files);
            continue;
        }
        files.push(path.relative(baseDir, fullPath));
    }
    files.sort();
    return files;
}

function findLiveDependenciesInDir(cleanupDir, protectedDirs = [cleanupDir]) {
    const issues = [];
    const seen = new Set();
    const checkPath = (relPath) => {
        if (seen.has(relPath)) return;
        const livePath = path.join(ROOT, relPath);
        if (!getLstatOrNull(livePath)) return;
        if (resolvesInsideDir(livePath, protectedDirs)) {
            seen.add(relPath);
            issues.push(`${relPath} (resolves inside or depends on ${cleanupDir})`);
        }
    };
    for (const entry of getRequiredEntries()) {
        checkPath(entry);
    }
    checkPath('bin');
    for (const relPath of getRequiredFiles()) {
        checkPath(relPath);
    }
    const sslRelRoot = path.join('server', 'node', 'ssl', 'certificate');
    checkPath(sslRelRoot);
    if (!seen.has(sslRelRoot)) {
        for (const relFile of listEntriesRecursiveSafe(path.join(ROOT, sslRelRoot))) {
            checkPath(path.join(sslRelRoot, relFile));
        }
    }
    return issues;
}

function findMissingLiveFiles(backupDir, cleanupDir = backupDir) {
    const missing = [];
    const seenUnsafe = new Set();
    const protectedDirs = cleanupDir === backupDir ? [backupDir] : [backupDir, cleanupDir];
    const checkUnsafe = (relPath, livePath) => {
        if (seenUnsafe.has(relPath)) return false;
        if (!getLstatOrNull(livePath)) return false;
        if (resolvesInsideDir(livePath, protectedDirs)) {
            seenUnsafe.add(relPath);
            missing.push(`${relPath} (resolves inside or depends on ${cleanupDir})`);
            return true;
        }
        return false;
    };
    const checkEntry = (relPath, existsFn = fs.existsSync, checkRunnable = false) => {
        const livePath = path.join(ROOT, relPath);
        if (!existsFn(path.join(backupDir, relPath))) {
            checkUnsafe(relPath, livePath);
            return;
        }
        if (!existsFn(livePath)) {
            missing.push(relPath);
        } else if (resolvesInsideDir(livePath, protectedDirs)) {
            seenUnsafe.add(relPath);
            missing.push(`${relPath} (resolves inside or depends on ${cleanupDir})`);
        } else if (checkRunnable) {
            const check = checkNodeRunnable(livePath);
            if (!check.ok) {
                missing.push(`${relPath} (${check.reason})`);
            }
        }
    };
    const nodeRelPath = getBundledNodeRelPath();
    for (const entry of getRequiredEntries()) {
        checkEntry(entry);
    }
    checkUnsafe('bin', path.join(ROOT, 'bin'));
    for (const relPath of getRequiredFiles()) {
        checkEntry(relPath, isRegularFile, relPath === nodeRelPath);
    }
    const sslRelRoot = path.join('server', 'node', 'ssl', 'certificate');
    const backupSslDir = path.join(backupDir, sslRelRoot);
    const liveSslDir = path.join(ROOT, sslRelRoot);
    checkUnsafe(sslRelRoot, liveSslDir);
    for (const relFile of listFilesRecursive(backupSslDir)) {
        const liveCert = path.join(liveSslDir, relFile);
        const relCert = path.join(sslRelRoot, relFile);
        if (!isRegularFile(liveCert)) {
            missing.push(relCert);
        } else if (resolvesInsideDir(liveCert, protectedDirs)) {
            seenUnsafe.add(relCert);
            missing.push(`${relCert} (resolves inside or depends on ${cleanupDir})`);
        }
    }
    if (!seenUnsafe.has(sslRelRoot)) {
        for (const relFile of listEntriesRecursiveSafe(liveSslDir)) {
            checkUnsafe(path.join(sslRelRoot, relFile), path.join(liveSslDir, relFile));
        }
    }
    return missing;
}

function listFilesRecursive(dir, baseDir = dir, files = []) {
    if (!fs.existsSync(dir)) return files;
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const fullPath = path.join(dir, entry.name);
        if (entry.isDirectory()) {
            listFilesRecursive(fullPath, baseDir, files);
            continue;
        }
        if (entry.isFile()) {
            files.push(path.relative(baseDir, fullPath));
        }
    }
    files.sort();
    return files;
}

function hashFile(filePath) {
    return crypto.createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
}

function areDirectoriesEquivalent(a, b) {
    const filesA = listFilesRecursive(a);
    const filesB = listFilesRecursive(b);
    if (filesA.length !== filesB.length) return false;

    for (let i = 0; i < filesA.length; i += 1) {
        if (filesA[i] !== filesB[i]) return false;
        const left = path.join(a, filesA[i]);
        const right = path.join(b, filesB[i]);
        const leftStat = fs.statSync(left);
        const rightStat = fs.statSync(right);
        if (leftStat.size !== rightStat.size) return false;
        if (hashFile(left) !== hashFile(right)) return false;
    }

    return true;
}

async function main() {
    const suffix = getPlatformSuffix();
    const current = getCurrentVersion();
    log(`Current version: ${current}`);
    log('Checking for updates...');

    const data = await httpsGet(`https://api.github.com/repos/${REPO}/releases/latest`);
    const release = JSON.parse(data.toString());
    const latest = release.tag_name;

    if (!latest) error('Could not determine latest version.');

    if (current === latest) {
        log(`Already up to date (${current}).`);
        return;
    }

    log(`New version available: ${latest}`);

    const asset = (release.assets || []).find(a => a.name.includes(suffix));
    if (!asset) {
        error(`No portable package found for ${suffix}. Download manually from:\n  ${release.html_url}`);
    }

    const tmpDir = path.join(ROOT, '.update-tmp');
    const inProgressMarker = path.join(tmpDir, 'in-progress');
    if (fs.existsSync(tmpDir)) {
        const prevBackup = path.join(tmpDir, 'backup');
        const hasPrevBackup = fs.existsSync(prevBackup);
        // Mirror server.cjs: only restore when the in-progress marker is still
        // present, because a leftover locked backup/PocketRisu.exe can survive
        // cleanup after a successful Windows update. Without a marker, preserve
        // the backup whenever required live files or backup certs are missing.
        if (hasPrevBackup) {
            if (fs.existsSync(inProgressMarker)) {
                log('Restoring files from previous interrupted update...');
                const restoreResult = restoreBackupIntoRoot(prevBackup, true);
                if (!restoreResult.ok) {
                    const details = restoreResult.failed.map(f => `${f.entry}: ${f.error}`).join('; ');
                    error(`Failed to restore files from previous interrupted update (${details}). Backup preserved at: ${prevBackup}`);
                }
            } else {
                let missing = [];
                try {
                    missing = findMissingLiveFiles(prevBackup, tmpDir);
                } catch (err) {
                    error(`Could not inspect previous update backup (${err.message}). Backup preserved at: ${prevBackup}`);
                }
                if (missing.length > 0) {
                    error(`Previous update backup has no in-progress marker, but required live files are missing or unsafe (${missing.join(', ')}). Backup preserved at: ${prevBackup}`);
                }
            }
        }
        // Always check live-path symlink dependencies on .update-tmp before removing it,
        // even when backup/ is absent, partial, or just finished restoring.
        let deps = [];
        try {
            deps = findLiveDependenciesInDir(tmpDir, hasPrevBackup ? [prevBackup, tmpDir] : [tmpDir]);
        } catch (err) {
            error(`Could not inspect previous update temp directory (${err.message}). Preserved at: ${hasPrevBackup ? prevBackup : tmpDir}`);
        }
        if (deps.length > 0) {
            error(`Previous update temp directory is still referenced by live files or could not be verified (${deps.join(', ')}). Preserved at: ${hasPrevBackup ? prevBackup : tmpDir}`);
        }
        try { fs.rmSync(tmpDir, { recursive: true, force: true }); } catch { /* locked leftovers tolerated */ }
    }
    fs.mkdirSync(tmpDir, { recursive: true });

    const downloadPath = path.join(tmpDir, asset.name);
    log(`Downloading ${asset.name}...`);
    await downloadToFile(asset.browser_download_url, downloadPath);

    log('Extracting...');
    const extractedPath = path.join(tmpDir, 'extracted');
    fs.mkdirSync(extractedPath, { recursive: true });
    if (asset.name.endsWith('.zip')) {
        try {
            execFileSync('tar', ['-xf', downloadPath, '-C', extractedPath], { stdio: 'inherit' });
        } catch {
            execFileSync(
                'powershell',
                ['-NoProfile', '-Command', 'Expand-Archive -LiteralPath $env:PR_ZIP -DestinationPath $env:PR_DEST -Force'],
                { stdio: 'inherit', env: { ...process.env, PR_ZIP: downloadPath, PR_DEST: extractedPath } },
            );
        }
    } else {
        execFileSync('tar', ['-xzf', downloadPath, '-C', extractedPath], { stdio: 'inherit' });
    }

    const extractedDir = path.join(tmpDir, 'extracted');
    const extractedRoot = resolveExtractedRoot(extractedDir);
    validateExtractedRoot(extractedRoot);
    const currentBin = path.join(ROOT, 'bin');
    const newBin = path.join(extractedRoot, 'bin');
    const skipBinReplacement = fs.existsSync(currentBin)
        && fs.existsSync(newBin)
        && isRunnableFile(path.join(currentBin, path.basename(getBundledNodeRelPath())))
        && areDirectoriesEquivalent(currentBin, newBin);
    if (skipBinReplacement) {
        log('Bundled Node unchanged; skipping bin/ replacement.');
    }

    // The certificate folder is not in the package: carry it into the new
    // server/ before Phase 1 moves the old one out (the in-app updater does the same).
    const sslSrc = path.join(ROOT, 'server', 'node', 'ssl', 'certificate');
    if (fs.existsSync(sslSrc)) {
        const sslDst = path.join(extractedRoot, 'server', 'node', 'ssl', 'certificate');
        fs.mkdirSync(path.dirname(sslDst), { recursive: true });
        fs.cpSync(sslSrc, sslDst, { recursive: true });
        log('Keeping SSL certificates.');
    }

    // Phase 1: move old files to backup (safer than immediate delete)
    log('Replacing files...');
    const keep = new Set(['save', 'backups', '.installed-version', MANIFEST_NAME, '.update-tmp', 'scripts', '.env', '.npmrc', '.portable']);
    if (isWin || skipBinReplacement) keep.add('bin');
    const customBackupKeep = getCustomBackupKeepEntry();
    if (customBackupKeep && !keep.has(customBackupKeep)) {
        log(`Preserving custom backup directory: ${customBackupKeep}/`);
        keep.add(customBackupKeep);
    }
    const newEntries = fs.readdirSync(extractedRoot);
    const oldManifest = readInstalledManifest();
    const managed = new Set([...newEntries, ...oldManifest.entries]);
    const backupDir = path.join(tmpDir, 'backup');
    fs.mkdirSync(backupDir, { recursive: true });
    fs.writeFileSync(inProgressMarker, new Date().toISOString());

    // A user file whose name collides with an entry the new release introduces
    // would be overwritten in Phase 2 — evacuate it to backups/ instead of
    // losing it. Only decidable when a previous manifest exists.
    const isConflict = (entry) => oldManifest.exists
        && !oldManifest.entries.includes(entry) && newEntries.includes(entry);
    const conflictDir = path.join(ROOT, 'backups', `update-conflict-${latest}`);
    // A retried update may have evacuated the same name before — never overwrite
    const conflictDest = (entry) => {
        let dest = path.join(conflictDir, entry);
        for (let n = 1; fs.existsSync(dest); n++) dest = path.join(conflictDir, `${entry}.${n}`);
        return dest;
    };

    const preserved = [];
    for (const entry of fs.readdirSync(ROOT)) {
        if (keep.has(entry)) continue;
        if (!managed.has(entry)) { preserved.push(entry); continue; }
        try {
            if (isConflict(entry)) {
                log(`User file "${entry}" collides with a new app file — moving it to backups/update-conflict-${latest}/`);
                fs.mkdirSync(conflictDir, { recursive: true });
                fs.renameSync(path.join(ROOT, entry), conflictDest(entry));
                continue;
            }
            fs.renameSync(path.join(ROOT, entry), path.join(backupDir, entry));
        } catch (e) {
            log(`Error backing up ${entry}: ${e.message}`);
            log('Restoring files already moved to backup...');
            const restoreResult = restoreBackupIntoRoot(backupDir, true);
            if (!restoreResult.ok) {
                const details = restoreResult.failed.map(f => `${f.entry}: ${f.error}`).join('; ');
                process.stderr.write(`[ERROR] Failed to restore some files (${details}). Backup preserved at: ${backupDir}\n`);
            }
            error(isWin
                ? 'Update failed because some files are in use. Close the running PocketRisu window/console first, then run update.bat again.'
                : 'Update failed because some files are in use. Stop the running server first, then try again.');
        }
    }
    if (preserved.length) {
        log(`Preserving user files: ${preserved.join(', ')}`);
    }

    // Phase 2: move new files from extracted to root
    const moved = [];
    const skipMove = new Set(['save', 'scripts']);
    if (isWin || skipBinReplacement) skipMove.add('bin');
    try {
        for (const entry of newEntries) {
            if (skipMove.has(entry)) continue;
            const src = path.join(extractedRoot, entry);
            const dest = path.join(ROOT, entry);
            // Phase 1 left the keep entries in place, so the rm below would
            // delete them: an older release shipped an empty backups/ (left by
            // the build's boot test) and replaced the user's server backups.
            if (keep.has(entry) && fs.existsSync(dest)) continue;
            if (fs.existsSync(dest)) {
                fs.rmSync(dest, { recursive: true, force: true });
            }
            fs.renameSync(src, dest);
            moved.push(entry);
        }
        validateRequiredPaths(ROOT, 'Installed update', { probeNode: !isWin });
    } catch (e) {
        // Restore from backup on failure
        log(`Error moving files: ${e.message}`);
        log('Restoring from backup...');
        const restoreResult = restoreBackupIntoRoot(backupDir, true);
        if (!restoreResult.ok) {
            const details = restoreResult.failed.map(f => `${f.entry}: ${f.error}`).join('; ');
            process.stderr.write(`[ERROR] Failed to restore some files (${details}). Backup preserved at: ${backupDir}\n`);
        }
        error('Update failed, previous version restored. Please try again.');
    }

    // Phase 3: update scripts/ from new release
    const newScripts = path.join(extractedRoot, 'scripts');
    if (fs.existsSync(newScripts)) {
        if (!fs.existsSync(path.join(ROOT, 'scripts'))) {
            fs.mkdirSync(path.join(ROOT, 'scripts'));
        }
        for (const f of fs.readdirSync(newScripts)) {
            fs.copyFileSync(path.join(newScripts, f), path.join(ROOT, 'scripts', f));
        }
    }

    // Record what this release shipped, so the next update knows which entries
    // are app-managed and can leave everything else (user files) alone.
    fs.writeFileSync(path.join(ROOT, MANIFEST_NAME), newEntries.join('\n') + '\n');

    // Phase 4 (Windows): stage bin/ update for update.bat post-step
    if (isWin) {
        const nodeExeName = path.basename(getBundledNodeRelPath());
        const newNodeCheck = checkNodeRunnable(path.join(newBin, nodeExeName));
        if (!newNodeCheck.ok) {
            error(`Downloaded Windows package has invalid ${path.join('bin', nodeExeName)} (${newNodeCheck.reason}). Update aborted before version finalize.`);
        }
        const stagedBin = path.join(tmpDir, 'new-bin');
        const skipBinUpdate = path.join(tmpDir, 'skip-bin-update');
        try { fs.rmSync(stagedBin, { recursive: true, force: true }); } catch { /* noop */ }
        try { fs.rmSync(skipBinUpdate, { force: true }); } catch { /* noop */ }
        if (skipBinReplacement) {
            fs.writeFileSync(skipBinUpdate, 'same');
        } else {
            fs.cpSync(newBin, stagedBin, { recursive: true });
            const stagedNodeCheck = checkNodeRunnable(path.join(stagedBin, nodeExeName));
            if (!stagedNodeCheck.ok) {
                error(`Staged Windows bin/ has invalid ${nodeExeName} (${stagedNodeCheck.reason}). Update aborted before version finalize.`);
            }
            log('Staged bundled Node update (will be applied after updater exits).');
        }
    }

    // Re-verify all required paths right before finalizing (updating version
    // marker or clearing in-progress). On failure, leave in-progress and
    // backup/ intact so the next run can restore the previous installation.
    try {
        validateRequiredPaths(ROOT, 'Installed update', { probeNode: !isWin });
    } catch (e) {
        error(`${e.message}. Update aborted before finalization; backup preserved at: ${backupDir}`);
    }

    if (!isWin) {
        let cleanupIssues = [];
        try {
            cleanupIssues = findMissingLiveFiles(backupDir, tmpDir);
        } catch (err) {
            cleanupIssues = [`could not inspect backup (${err.message})`];
        }
        if (cleanupIssues.length > 0) {
            error(`Installed files still depend on ${tmpDir} or could not be verified (${cleanupIssues.join(', ')}). Update aborted before finalization; backup preserved at: ${backupDir}`);
        }
    }

    // Write version marker after all file replacement is truly complete.
    // On Windows, update.bat finalizes this after bin/ replacement succeeds.
    // Keep .update-tmp/in-progress (and backup/) until finalization finishes.
    if (isWin) {
        fs.writeFileSync(path.join(tmpDir, 'latest-version'), latest);
        log('Staged version marker update for post-step finalize.');
    } else {
        fs.writeFileSync(path.join(ROOT, '.installed-version'), latest);
    }

    // Cleanup — on Windows, update.bat clears in-progress and .update-tmp
    // after bin/ replacement and .installed-version copy succeed.
    if (isWin) {
        log('Leaving .update-tmp (including in-progress marker) for update.bat post-step cleanup.');
    } else {
        try { fs.rmSync(inProgressMarker, { force: true }); } catch { /* noop */ }
        try { fs.rmSync(tmpDir, { recursive: true, force: true }); }
        catch { log('Warning: could not remove .update-tmp, you can delete it manually.'); }
    }

    log(`Update complete! ${current} → ${latest}`);
    log('');
    if (isWin) {
        log('Restart by running PocketRisu.exe');
    } else {
        log('Restart by running ./start.sh');
    }
}

main().catch((e) => error(e.message));
