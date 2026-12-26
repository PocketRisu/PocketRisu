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
    const arch = process.arch === 'arm64' ? 'arm64' : 'x64';
    if (isWin) return `win-${arch}`;
    if (process.platform === 'darwin') return `macos-${arch}`;
    return `linux-${arch}`;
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

function isRunnableFile(filePath) {
    return isRegularFile(filePath) && hasExecutePermission(filePath);
}

function normalizePathForCompare(targetPath) {
    const resolved = path.resolve(targetPath);
    return isWin ? resolved.toLowerCase() : resolved;
}

function resolveRealPathOrNull(targetPath) {
    try {
        return fs.realpathSync(targetPath);
    } catch {
        return null;
    }
}

function resolvesInsideDir(startPath, dirPath) {
    if (!fs.existsSync(dirPath)) return false;
    const realDir = fs.realpathSync(dirPath);
    const normDir = normalizePathForCompare(realDir);
    const dirPrefix = normDir.endsWith(path.sep) ? normDir : normDir + path.sep;
    const isInside = (candidate) => {
        const norm = normalizePathForCompare(candidate);
        return norm === normDir || norm.startsWith(dirPrefix);
    };

    const seen = new Set();
    let current = path.resolve(startPath);
    for (let depth = 0; depth < 40; depth += 1) {
        if (isInside(current)) return true;
        const parentReal = resolveRealPathOrNull(path.dirname(current));
        if (parentReal && isInside(path.join(parentReal, path.basename(current)))) {
            return true;
        }
        const key = normalizePathForCompare(current);
        if (seen.has(key)) return false;
        seen.add(key);
        let lst;
        try {
            lst = fs.lstatSync(current);
        } catch {
            return false;
        }
        if (!lst.isSymbolicLink()) break;
        const linkTarget = fs.readlinkSync(current);
        current = path.resolve(path.dirname(current), linkTarget);
    }
    const finalReal = resolveRealPathOrNull(startPath);
    return finalReal ? isInside(finalReal) : false;
}

function findMissingRequiredPaths(rootDir) {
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
        } else if (relPath === nodeRelPath && !hasExecutePermission(fullPath)) {
            missing.push(`${relPath} (not executable)`);
        }
    }
    return missing;
}

function validateRequiredPaths(rootDir, context) {
    const missing = findMissingRequiredPaths(rootDir);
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

function findMissingLiveFiles(backupDir, cleanupDir = backupDir) {
    const missing = [];
    const checkEntry = (relPath, existsFn = fs.existsSync, checkExec = false) => {
        if (!existsFn(path.join(backupDir, relPath))) return;
        const livePath = path.join(ROOT, relPath);
        if (!existsFn(livePath)) {
            missing.push(relPath);
        } else if (resolvesInsideDir(livePath, cleanupDir)) {
            missing.push(`${relPath} (resolves inside ${cleanupDir})`);
        } else if (checkExec && !hasExecutePermission(livePath)) {
            missing.push(`${relPath} (not executable)`);
        }
    };
    const nodeRelPath = getBundledNodeRelPath();
    for (const entry of getRequiredEntries()) {
        checkEntry(entry);
    }
    for (const relPath of getRequiredFiles()) {
        checkEntry(relPath, isRegularFile, relPath === nodeRelPath);
    }
    const backupSslDir = path.join(backupDir, 'server', 'node', 'ssl', 'certificate');
    const liveSslDir = path.join(ROOT, 'server', 'node', 'ssl', 'certificate');
    for (const relFile of listFilesRecursive(backupSslDir)) {
        const liveCert = path.join(liveSslDir, relFile);
        const relCert = path.join('server', 'node', 'ssl', 'certificate', relFile);
        if (!isRegularFile(liveCert)) {
            missing.push(relCert);
        } else if (resolvesInsideDir(liveCert, cleanupDir)) {
            missing.push(`${relCert} (resolves inside ${cleanupDir})`);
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

    const suffix = getPlatformSuffix();
    const asset = (release.assets || []).find(a => a.name.includes(suffix));
    if (!asset) {
        error(`No portable package found for ${suffix}. Download manually from:\n  ${release.html_url}`);
    }

    const tmpDir = path.join(ROOT, '.update-tmp');
    const inProgressMarker = path.join(tmpDir, 'in-progress');
    if (fs.existsSync(tmpDir)) {
        const prevBackup = path.join(tmpDir, 'backup');
        // Mirror server.cjs: only restore when the in-progress marker is still
        // present, because a leftover locked backup/PocketRisu.exe can survive
        // cleanup after a successful Windows update. Without a marker, preserve
        // the backup whenever required live files or backup certs are missing.
        if (fs.existsSync(prevBackup)) {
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
        validateRequiredPaths(ROOT, 'Installed update');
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
        if (!isRegularFile(path.join(newBin, nodeExeName))) {
            error(`Downloaded Windows package is missing ${path.join('bin', nodeExeName)}. Update aborted before version finalize.`);
        }
        const stagedBin = path.join(tmpDir, 'new-bin');
        const skipBinUpdate = path.join(tmpDir, 'skip-bin-update');
        try { fs.rmSync(stagedBin, { recursive: true, force: true }); } catch { /* noop */ }
        try { fs.rmSync(skipBinUpdate, { force: true }); } catch { /* noop */ }
        if (skipBinReplacement) {
            fs.writeFileSync(skipBinUpdate, 'same');
        } else {
            fs.cpSync(newBin, stagedBin, { recursive: true });
            if (!isRegularFile(path.join(stagedBin, nodeExeName))) {
                error(`Staged Windows bin/ is missing ${nodeExeName}. Update aborted before version finalize.`);
            }
            log('Staged bundled Node update (will be applied after updater exits).');
        }
    }

    // Re-verify all required paths right before finalizing (updating version
    // marker or clearing in-progress). On failure, leave in-progress and
    // backup/ intact so the next run can restore the previous installation.
    try {
        validateRequiredPaths(ROOT, 'Installed update');
    } catch (e) {
        error(`${e.message}. Update aborted before finalization; backup preserved at: ${backupDir}`);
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
