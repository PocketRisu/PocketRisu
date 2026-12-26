// @vitest-environment node
import { afterEach, describe, expect, test } from 'vitest'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const REPO_ROOT = path.resolve(__dirname, '..')
const UPDATER_SRC = path.join(REPO_ROOT, 'scripts', 'updater.cjs')
const RELEASE_WORKFLOW = path.join(REPO_ROOT, '.github', 'workflows', 'release.yml')

const tempDirs: string[] = []

function makeTempDir(prefix: string): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  tempDirs.push(dir)
  return dir
}

function writeFile(filePath: string, content: string): void {
  fs.mkdirSync(path.dirname(filePath), { recursive: true })
  fs.writeFileSync(filePath, content, 'utf-8')
}

function getExpectedSuffix(platform: NodeJS.Platform): string {
  const arch = process.arch === 'arm64' ? 'arm64' : 'x64'
  if (platform === 'win32') return `win-${arch}`
  if (platform === 'darwin') return `macos-${arch}`
  return `linux-${arch}`
}

function getBundledNodeRelPath(platform: NodeJS.Platform): string {
  return path.join('bin', platform === 'win32' ? 'node.exe' : 'node')
}

function createFakeInstall(root: string, options: {
  platform?: NodeJS.Platform
  version?: string
  serverContent?: string
  distContent?: string
  binContent?: string
  certContent?: string
  withBin?: boolean
  withServer?: boolean
  withCert?: boolean
} = {}): void {
  const {
    platform = 'linux',
    version = 'v1.0.0',
    serverContent = 'server-v1',
    distContent = '<html>v1</html>',
    binContent = 'node-v1',
    certContent = 'cert-v1',
    withBin = true,
    withServer = true,
    withCert = false,
  } = options

  writeFile(path.join(root, 'scripts', 'updater.cjs'), fs.readFileSync(UPDATER_SRC, 'utf-8'))
  writeFile(path.join(root, '.installed-version'), version)
  writeFile(path.join(root, 'package.json'), JSON.stringify({ name: 'pocketrisu', version: version.replace(/^v/, '') }))
  writeFile(path.join(root, 'dist', 'index.html'), distContent)
  if (withBin) {
    writeFile(path.join(root, getBundledNodeRelPath(platform)), binContent)
  } else {
    // Keep bin/ present with another file so tests catch missing node executable itself
    writeFile(path.join(root, 'bin', platform === 'win32' ? 'cloudflared.exe' : 'cloudflared'), 'cf-v1')
  }
  if (withServer) {
    writeFile(path.join(root, 'server', 'node', 'server.cjs'), serverContent)
  }
  if (withCert) {
    writeFile(path.join(root, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), certContent)
  }
  writeFile(
    path.join(root, '.installed-manifest'),
    ['dist', 'server', 'package.json', 'bin'].join('\n') + '\n',
  )
}

function createUpdateArchive(platform: NodeJS.Platform, version = 'v1.1.0', options: {
  serverContent?: string
  distContent?: string
  binContent?: string
  withBinNode?: boolean
  withServerFile?: boolean
  withDistIndex?: boolean
} = {}): { archivePath: string; assetName: string } {
  const work = makeTempDir('risu-updater-pkg-')
  const pkgRoot = path.join(work, 'pkg')
  const {
    serverContent = 'server-v2',
    distContent = '<html>v2</html>',
    binContent = 'node-v2',
    withBinNode = true,
    withServerFile = true,
    withDistIndex = true,
  } = options

  writeFile(path.join(pkgRoot, 'package.json'), JSON.stringify({ name: 'pocketrisu', version: version.replace(/^v/, '') }))
  if (withDistIndex) {
    writeFile(path.join(pkgRoot, 'dist', 'index.html'), distContent)
  } else {
    writeFile(path.join(pkgRoot, 'dist', 'other.txt'), 'placeholder')
  }
  if (withServerFile) {
    writeFile(path.join(pkgRoot, 'server', 'node', 'server.cjs'), serverContent)
  } else {
    writeFile(path.join(pkgRoot, 'server', 'node', 'other.txt'), 'placeholder')
  }
  if (withBinNode) {
    writeFile(path.join(pkgRoot, getBundledNodeRelPath(platform)), binContent)
  } else {
    writeFile(path.join(pkgRoot, 'bin', platform === 'win32' ? 'cloudflared.exe' : 'cloudflared'), 'cf-v2')
  }
  writeFile(path.join(pkgRoot, 'scripts', 'updater.cjs'), fs.readFileSync(UPDATER_SRC, 'utf-8'))

  const suffix = getExpectedSuffix(platform)
  const assetName = `PocketRisu-${version}-${suffix}.tar.gz`
  const archivePath = path.join(work, assetName)
  execFileSync('tar', ['-czf', archivePath, '-C', pkgRoot, '.'])
  return { archivePath, assetName }
}

function writePreloadScript(dir: string): string {
  const preloadPath = path.join(dir, 'preload.cjs')
  writeFile(preloadPath, `
const { EventEmitter } = require('node:events');
const { Readable } = require('node:stream');
const fs = require('node:fs');
const https = require('node:https');
const path = require('node:path');

if (process.env.TEST_PLATFORM) {
  Object.defineProperty(process, 'platform', { value: process.env.TEST_PLATFORM });
}

if (process.env.TEST_FAIL_VERSION_WRITE === '1' || process.env.TEST_DELETE_BEFORE_VERSION_FINALIZE) {
  const origWriteFileSync = fs.writeFileSync.bind(fs);
  fs.writeFileSync = (file, data, opts) => {
    if (process.env.TEST_FAIL_VERSION_WRITE === '1' && typeof file === 'string' && path.basename(file) === '.installed-version') {
      const err = new Error('EACCES: simulated .installed-version write failure');
      err.code = 'EACCES';
      throw err;
    }
    const result = origWriteFileSync(file, data, opts);
    if (process.env.TEST_DELETE_BEFORE_VERSION_FINALIZE && typeof file === 'string' && path.basename(file) === '.installed-manifest') {
      const target = path.join(path.dirname(file), process.env.TEST_DELETE_BEFORE_VERSION_FINALIZE);
      fs.rmSync(target, { force: true });
    }
    return result;
  };
}

if (process.env.TEST_NON_EXEC_PATHS) {
  const blocked = new Set(JSON.parse(process.env.TEST_NON_EXEC_PATHS).map((p) => path.resolve(p).toLowerCase()));
  const clearReplaced = (target) => {
    if (typeof target !== 'string') return;
    const norm = path.resolve(target).toLowerCase();
    const prefix = norm.endsWith(path.sep) ? norm : norm + path.sep;
    for (const entry of [...blocked]) {
      if (entry === norm || entry.startsWith(prefix)) {
        blocked.delete(entry);
      }
    }
  };
  const origAccessSync = fs.accessSync.bind(fs);
  fs.accessSync = (file, mode) => {
    const isExecCheck = typeof mode === 'number' && (mode & fs.constants.X_OK) !== 0;
    if (isExecCheck && typeof file === 'string' && blocked.has(path.resolve(file).toLowerCase())) {
      const err = new Error('EACCES: permission denied, access ' + file);
      err.code = 'EACCES';
      throw err;
    }
    return origAccessSync(file, mode);
  };
  const origRenameForExec = fs.renameSync.bind(fs);
  fs.renameSync = (src, dest) => {
    const result = origRenameForExec(src, dest);
    // Once a mocked non-executable path (or its parent dir) is moved away, the
    // replacement inode placed there afterwards represents the new package file.
    clearReplaced(src);
    return result;
  };
}

if (process.env.TEST_SYMLINKS) {
  const linkMap = new Map(
    Object.entries(JSON.parse(process.env.TEST_SYMLINKS)).map(([k, v]) => [path.resolve(k).toLowerCase(), String(v)]),
  );
  const origLstatSync = fs.lstatSync.bind(fs);
  const origReadlinkSync = fs.readlinkSync.bind(fs);
  const origStatSync = fs.statSync.bind(fs);
  const origRealpathSync = fs.realpathSync.bind(fs);
  const origAccessSync = fs.accessSync.bind(fs);
  const origExistsSync = fs.existsSync.bind(fs);
  const keyOf = (p) => path.resolve(String(p)).toLowerCase();
  const resolveVirtual = (p) => {
    let cur = path.resolve(String(p));
    for (let i = 0; i < 40; i += 1) {
      const target = linkMap.get(keyOf(cur));
      if (!target) return cur;
      cur = path.resolve(path.dirname(cur), target);
    }
    const err = new Error('ELOOP: too many symbolic links encountered');
    err.code = 'ELOOP';
    throw err;
  };
  fs.lstatSync = (file, opts) => {
    if (typeof file === 'string' && linkMap.has(keyOf(file))) {
      return { isSymbolicLink: () => true, isFile: () => false, isDirectory: () => false };
    }
    return origLstatSync(file, opts);
  };
  fs.readlinkSync = (file, opts) => {
    if (typeof file === 'string' && linkMap.has(keyOf(file))) {
      return linkMap.get(keyOf(file));
    }
    return origReadlinkSync(file, opts);
  };
  fs.statSync = (file, opts) => origStatSync(resolveVirtual(file), opts);
  fs.realpathSync = Object.assign((file, opts) => origRealpathSync(resolveVirtual(file), opts), origRealpathSync);
  fs.accessSync = (file, mode) => origAccessSync(resolveVirtual(file), mode);
  fs.existsSync = (file) => {
    try { return origExistsSync(resolveVirtual(file)); } catch { return false; }
  };
}

if (process.env.TEST_FAIL_RESTORE_RENAME === '1') {
  const origRenameSync = fs.renameSync.bind(fs);
  fs.renameSync = (src, dest) => {
    if (typeof src === 'string' && src.includes(path.join('.update-tmp', 'backup'))) {
      const err = new Error('EBUSY: simulated locked file during restore');
      err.code = 'EBUSY';
      throw err;
    }
    return origRenameSync(src, dest);
  };
}

https.get = (url, opts, cb) => {
  if (typeof opts === 'function') { cb = opts; }
  const req = new EventEmitter();
  req.destroy = () => {};
  process.nextTick(() => {
    if (String(url).includes('/releases/latest')) {
      const body = Buffer.from(JSON.stringify({
        tag_name: process.env.TEST_LATEST_VERSION || 'v1.1.0',
        html_url: 'https://example.invalid/release',
        assets: [{
          name: process.env.TEST_ASSET_NAME || 'PocketRisu-v1.1.0-linux-x64.tar.gz',
          browser_download_url: 'https://fake.local/' + (process.env.TEST_ASSET_NAME || 'asset.tar.gz'),
        }],
      }));
      const res = Readable.from([body]);
      res.statusCode = 200;
      res.headers = { 'content-length': String(body.length) };
      cb(res);
      return;
    }
    if (String(url).startsWith('https://fake.local/')) {
      if (process.env.TEST_FAIL_DOWNLOAD === '1') {
        const res = new Readable({ read() { this.push(null); } });
        res.statusCode = Number(process.env.TEST_DOWNLOAD_STATUS || '500');
        res.headers = {};
        cb(res);
        return;
      }
      const data = fs.readFileSync(process.env.TEST_ARCHIVE_PATH);
      const res = Readable.from([data]);
      res.statusCode = 200;
      res.headers = { 'content-length': String(data.length) };
      cb(res);
      return;
    }
    req.emit('error', new Error('Unexpected URL in test preload: ' + url));
  });
  return req;
};
`)
  return preloadPath
}

function runUpdater(root: string, options: {
  platform: NodeJS.Platform
  archivePath?: string
  assetName?: string
  latestVersion?: string
  failDownload?: boolean
  downloadStatus?: number
  failVersionWrite?: boolean
  failRestoreRename?: boolean
  deleteBeforeVersionFinalize?: string
  nonExecPaths?: string[]
  symlinks?: Record<string, string>
}) {
  const preloadPath = writePreloadScript(makeTempDir('risu-updater-preload-'))
  return spawnSync(process.execPath, ['--require', preloadPath, path.join(root, 'scripts', 'updater.cjs')], {
    cwd: root,
    encoding: 'utf-8',
    env: {
      ...process.env,
      TEST_PLATFORM: options.platform,
      TEST_ARCHIVE_PATH: options.archivePath ?? '',
      TEST_ASSET_NAME: options.assetName ?? `PocketRisu-v1.1.0-${getExpectedSuffix(options.platform)}.tar.gz`,
      TEST_LATEST_VERSION: options.latestVersion ?? 'v1.1.0',
      TEST_FAIL_DOWNLOAD: options.failDownload ? '1' : '0',
      TEST_DOWNLOAD_STATUS: options.downloadStatus ? String(options.downloadStatus) : '',
      TEST_FAIL_VERSION_WRITE: options.failVersionWrite ? '1' : '0',
      TEST_FAIL_RESTORE_RENAME: options.failRestoreRename ? '1' : '0',
      TEST_DELETE_BEFORE_VERSION_FINALIZE: options.deleteBeforeVersionFinalize ?? '',
      TEST_NON_EXEC_PATHS: options.nonExecPaths ? JSON.stringify(options.nonExecPaths) : '',
      TEST_SYMLINKS: options.symlinks ? JSON.stringify(options.symlinks) : '',
    },
  })
}

function tryCreateFileSymlink(target: string, linkPath: string): boolean {
  try {
    fs.symlinkSync(target, linkPath, 'file')
    return true
  } catch (err: unknown) {
    if (process.platform === 'win32' && (err as NodeJS.ErrnoException)?.code === 'EPERM') {
      return false
    }
    throw err
  }
}

function extractUpdateBatFromWorkflow(): string {
  const workflow = fs.readFileSync(RELEASE_WORKFLOW, 'utf-8')
  const match = workflow.match(/printf '([^']+)' > portable\/update\.bat/)
  if (!match) {
    throw new Error('Could not find portable/update.bat printf line in release.yml')
  }
  return match[1]
    .replace(/%%/g, '%')
    .replace(/\\\\/g, '\\')
    .replace(/\\r\\n/g, '\r\n')
    .replace(/\bpause\r\n/g, '')
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()!
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe('scripts/updater.cjs recovery and finalization', () => {
  test('failed .installed-version write keeps in-progress marker and backup so next run rolls back even if download fails', () => {
    const root = makeTempDir('risu-updater-verfail-')
    createFakeInstall(root, { version: 'v1.0.0', serverContent: 'server-v1', distContent: '<html>v1</html>' })
    const { archivePath, assetName } = createUpdateArchive('linux', 'v1.1.0', {
      serverContent: 'server-v2',
      distContent: '<html>v2</html>',
    })

    const run1 = runUpdater(root, {
      platform: 'linux',
      archivePath,
      assetName,
      failVersionWrite: true,
    })
    expect(run1.status).not.toBe(0)
    expect(run1.stderr).toContain('simulated .installed-version write failure')
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')
    expect(fs.existsSync(path.join(root, '.update-tmp', 'in-progress'))).toBe(true)
    expect(fs.readFileSync(path.join(root, '.update-tmp', 'backup', 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v1')

    const run2 = runUpdater(root, {
      platform: 'linux',
      assetName,
      failDownload: true,
    })
    expect(run2.status).not.toBe(0)
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v1')
    expect(fs.readFileSync(path.join(root, 'dist', 'index.html'), 'utf-8')).toBe('<html>v1</html>')
  })

  test('Windows staging keeps in-progress marker and backup alive until update.bat finishes', () => {
    const root = makeTempDir('risu-updater-win-')
    createFakeInstall(root, { platform: 'win32', version: 'v1.0.0', serverContent: 'server-v1', binContent: 'node-v1' })
    const { archivePath, assetName } = createUpdateArchive('win32', 'v1.1.0', {
      serverContent: 'server-v2',
      binContent: 'node-v2',
    })

    const run1 = runUpdater(root, {
      platform: 'win32',
      archivePath,
      assetName,
    })
    expect(run1.status).toBe(0)
    expect(fs.existsSync(path.join(root, '.update-tmp', 'in-progress'))).toBe(true)
    expect(fs.existsSync(path.join(root, '.update-tmp', 'backup', 'server', 'node', 'server.cjs'))).toBe(true)
    expect(fs.existsSync(path.join(root, '.update-tmp', 'new-bin', 'node.exe'))).toBe(true)
    expect(fs.readFileSync(path.join(root, '.update-tmp', 'latest-version'), 'utf-8').trim()).toBe('v1.1.0')
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')

    // Next run before Windows post-step finishes must roll back cleanly even if download fails
    const run2 = runUpdater(root, {
      platform: 'win32',
      assetName,
      failDownload: true,
    })
    expect(run2.status).not.toBe(0)
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v1')
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')
  })

  test.skipIf(process.platform !== 'win32')('release.yml update.bat clears in-progress only after .installed-version copy succeeds', async () => {
    const batBody = extractUpdateBatFromWorkflow()
    // 1. Failure when copying .installed-version (read-only target file causes copy /Y to fail)
    const failRoot = makeTempDir('risu-update-bat-fail-')
    writeFile(path.join(failRoot, 'bin', 'node.exe'), '')
    writeFile(path.join(failRoot, 'bin', 'node.bin'), 'node-v1')
    writeFile(path.join(failRoot, '.update-tmp', 'in-progress'), '2026-12-25T00:00:00.000Z')
    writeFile(path.join(failRoot, '.update-tmp', 'backup', 'server', 'node', 'server.cjs'), 'server-v1')
    writeFile(path.join(failRoot, '.update-tmp', 'latest-version'), 'v1.1.0')
    writeFile(path.join(failRoot, '.update-tmp', 'skip-bin-update'), 'same')
    const versionFile = path.join(failRoot, '.installed-version')
    writeFile(versionFile, 'v1.0.0')
    execFileSync('attrib', ['+R', versionFile])
    try {
      // Stub updater exit 0 by replacing the node call with cmd exit /b 0 equivalent
      const failBat = batBody.replace('"%~dp0bin\\node.exe" "%~dp0scripts\\updater.cjs"', 'ver >nul')
      writeFile(path.join(failRoot, 'update.bat'), failBat)
      const failRes = spawnSync('cmd.exe', ['/c', path.join(failRoot, 'update.bat')], { cwd: failRoot, encoding: 'utf-8' })
      expect(failRes.status).toBe(1)
      expect(fs.readFileSync(versionFile, 'utf-8').trim()).toBe('v1.0.0')
      expect(fs.existsSync(path.join(failRoot, '.update-tmp', 'in-progress'))).toBe(true)
      expect(fs.existsSync(path.join(failRoot, '.update-tmp', 'backup', 'server', 'node', 'server.cjs'))).toBe(true)
    } finally {
      execFileSync('attrib', ['-R', versionFile])
    }

    // 2. Success clears in-progress even when a locked backup file survives rmdir
    const okRoot = makeTempDir('risu-update-bat-ok-')
    writeFile(path.join(okRoot, 'bin', 'node.exe'), 'node-v1')
    writeFile(path.join(okRoot, '.update-tmp', 'in-progress'), '2026-12-25T00:00:00.000Z')
    const lockedPath = path.join(okRoot, '.update-tmp', 'backup', 'PocketRisu.exe')
    writeFile(lockedPath, 'locked-exe')
    writeFile(path.join(okRoot, '.update-tmp', 'latest-version'), 'v1.1.0')
    writeFile(path.join(okRoot, '.update-tmp', 'new-bin', 'node.exe'), 'node-v2')
    const okBat = batBody.replace('"%~dp0bin\\node.exe" "%~dp0scripts\\updater.cjs"', 'ver >nul')
    writeFile(path.join(okRoot, 'update.bat'), okBat)

    // Hold a file lock on backup/PocketRisu.exe while update.bat runs
    const locker = spawn(
      process.execPath,
      ['-e', `const fs = require('fs'); const fd = fs.openSync(process.argv[1], 'r+'); console.log('locked'); setTimeout(() => { fs.closeSync(fd); }, 10000);`, lockedPath],
      { stdio: ['ignore', 'pipe', 'pipe'] },
    )
    try {
      await new Promise<void>((resolve, reject) => {
        locker.stdout.once('data', () => resolve())
        locker.once('error', reject)
        locker.once('exit', (code) => reject(new Error(`locker exited early: ${code}`)))
      })
      const okRes = spawnSync('cmd.exe', ['/c', path.join(okRoot, 'update.bat')], { cwd: okRoot, encoding: 'utf-8' })
      expect(okRes.status).toBe(0)
      expect(fs.readFileSync(path.join(okRoot, '.installed-version'), 'utf-8').trim()).toBe('v1.1.0')
      expect(fs.readFileSync(path.join(okRoot, 'bin', 'node.exe'), 'utf-8')).toBe('node-v2')
      expect(fs.existsSync(path.join(okRoot, '.update-tmp', 'in-progress'))).toBe(false)
    } finally {
      locker.kill()
      await new Promise<void>((resolve) => locker.once('exit', () => resolve()))
    }
  })

  test('unmarked backup with missing live server and certificate files is preserved and its path is reported', () => {
    const root = makeTempDir('risu-updater-nomarker-')
    createFakeInstall(root, { version: 'v1.0.0', withServer: false, withCert: false })
    const backupDir = path.join(root, '.update-tmp', 'backup')
    writeFile(path.join(backupDir, 'server', 'node', 'server.cjs'), 'only-server-copy')
    writeFile(path.join(backupDir, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'only-cert-copy')

    const res = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(backupDir)
    expect(res.stderr).toContain('server')
    expect(res.stderr).toContain('cert.pem')
    expect(fs.readFileSync(path.join(backupDir, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('only-server-copy')
    expect(fs.readFileSync(path.join(backupDir, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'utf-8')).toBe('only-cert-copy')
  })

  test('unmarked backup with healthy live server but missing live SSL cert preserves backup and reports location', () => {
    const root = makeTempDir('risu-updater-certonly-')
    createFakeInstall(root, { version: 'v1.0.0', withServer: true, withCert: false })
    const backupDir = path.join(root, '.update-tmp', 'backup')
    writeFile(path.join(backupDir, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'only-cert-copy')

    const res = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(backupDir)
    expect(res.stderr).toContain('cert.pem')
    expect(fs.readFileSync(path.join(backupDir, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'utf-8')).toBe('only-cert-copy')
  })

  test('marked backup whose restoration fails is preserved with in-progress marker and its path is reported', () => {
    const root = makeTempDir('risu-updater-restorefail-')
    createFakeInstall(root, { version: 'v1.0.0', serverContent: 'live-server' })
    const backupDir = path.join(root, '.update-tmp', 'backup')
    writeFile(path.join(root, '.update-tmp', 'in-progress'), '2026-12-25T00:00:00.000Z')
    writeFile(path.join(backupDir, 'server', 'node', 'server.cjs'), 'backup-server')

    const res = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
      failRestoreRename: true,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(backupDir)
    expect(fs.existsSync(path.join(root, '.update-tmp', 'in-progress'))).toBe(true)
    expect(fs.readFileSync(path.join(backupDir, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('backup-server')
  })

  test('healthy complete live install ignores unrelated stale unmarked backup and cleans it up', () => {
    const root = makeTempDir('risu-updater-stale-')
    createFakeInstall(root, {
      version: 'v1.0.0',
      serverContent: 'live-server-current',
      certContent: 'live-cert-current',
      withServer: true,
      withCert: true,
    })
    const backupDir = path.join(root, '.update-tmp', 'backup')
    writeFile(path.join(backupDir, 'server', 'node', 'server.cjs'), 'stale-old-server')
    writeFile(path.join(backupDir, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'stale-old-cert')

    // Even if download fails, live files are NOT overwritten by the stale backup
    const failRes = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
    })
    expect(failRes.status).not.toBe(0)
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('live-server-current')
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'utf-8')).toBe('live-cert-current')
    expect(fs.existsSync(backupDir)).toBe(false)

    // Recreate stale backup and verify full update succeeds without losing live cert
    writeFile(path.join(backupDir, 'server', 'node', 'server.cjs'), 'stale-old-server')
    writeFile(path.join(backupDir, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'stale-old-cert')
    const { archivePath, assetName } = createUpdateArchive('linux', 'v1.1.0', {
      serverContent: 'server-v2',
    })

    const res = runUpdater(root, {
      platform: 'linux',
      archivePath,
      assetName,
    })
    expect(res.status).toBe(0)
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.1.0')
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v2')
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'ssl', 'certificate', 'cert.pem'), 'utf-8')).toBe('live-cert-current')
    expect(fs.existsSync(path.join(root, '.update-tmp'))).toBe(false)
  })

  test.each([
    { platform: 'darwin' as const, label: 'macOS (bin/node)' },
    { platform: 'linux' as const, label: 'Linux (bin/node)' },
    { platform: 'win32' as const, label: 'Windows (bin/node.exe)' },
  ])('unmarked backup with only copy of bundled Node executable is preserved on $label', ({ platform }) => {
    const root = makeTempDir(`risu-updater-missingnode-${platform}-`)
    createFakeInstall(root, { platform, version: 'v1.0.0', withBin: false, withServer: true, withCert: true })
    const backupDir = path.join(root, '.update-tmp', 'backup')
    const nodeRel = getBundledNodeRelPath(platform)
    writeFile(path.join(backupDir, nodeRel), 'only-node-copy')

    const res = runUpdater(root, {
      platform,
      failDownload: true,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(backupDir)
    expect(res.stderr).toContain(nodeRel)
    expect(fs.readFileSync(path.join(backupDir, nodeRel), 'utf-8')).toBe('only-node-copy')
  })

  test.each([
    { platform: 'darwin' as const, missing: 'bin/node', pkgOpts: { withBinNode: false } },
    { platform: 'linux' as const, missing: 'bin/node', pkgOpts: { withBinNode: false } },
    { platform: 'win32' as const, missing: 'bin/node.exe', pkgOpts: { withBinNode: false } },
    { platform: 'linux' as const, missing: 'server/node/server.cjs', pkgOpts: { withServerFile: false } },
    { platform: 'linux' as const, missing: 'dist/index.html', pkgOpts: { withDistIndex: false } },
  ])('package missing $missing ($platform) is rejected before replacing live install', ({ platform, missing, pkgOpts }) => {
    const root = makeTempDir(`risu-updater-pkgmiss-${platform}-`)
    createFakeInstall(root, {
      platform,
      version: 'v1.0.0',
      serverContent: 'server-v1',
      distContent: '<html>v1</html>',
      binContent: 'node-v1',
    })
    const { archivePath, assetName } = createUpdateArchive(platform, 'v1.1.0', pkgOpts)
    const expectedPath = path.join(...missing.split('/'))

    const res = runUpdater(root, {
      platform,
      archivePath,
      assetName,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(expectedPath)
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v1')
    expect(fs.readFileSync(path.join(root, 'dist', 'index.html'), 'utf-8')).toBe('<html>v1</html>')
    expect(fs.readFileSync(path.join(root, getBundledNodeRelPath(platform)), 'utf-8')).toBe('node-v1')
    expect(fs.existsSync(path.join(root, '.update-tmp', 'in-progress'))).toBe(false)
  })

  test.each([
    { platform: 'linux' as const, relTarget: path.join('bin', 'node') },
    { platform: 'win32' as const, relTarget: path.join('bin', 'node.exe') },
    { platform: 'linux' as const, relTarget: path.join('server', 'node', 'server.cjs') },
    { platform: 'linux' as const, relTarget: path.join('dist', 'index.html') },
  ])('missing $relTarget ($platform) before finalize aborts without updating version or clearing in-progress', ({ platform, relTarget }) => {
    const root = makeTempDir(`risu-updater-prefinalize-${platform}-`)
    createFakeInstall(root, {
      platform,
      version: 'v1.0.0',
      serverContent: 'server-v1',
      distContent: '<html>v1</html>',
      binContent: 'node-v1',
    })
    const { archivePath, assetName } = createUpdateArchive(platform, 'v1.1.0', {
      serverContent: 'server-v2',
      distContent: '<html>v2</html>',
      binContent: 'node-v2',
    })

    const res = runUpdater(root, {
      platform,
      archivePath,
      assetName,
      deleteBeforeVersionFinalize: relTarget,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(relTarget)
    expect(res.stderr).toContain(path.join(root, '.update-tmp', 'backup'))
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')
    expect(fs.existsSync(path.join(root, '.update-tmp', 'latest-version'))).toBe(false)
    expect(fs.existsSync(path.join(root, '.update-tmp', 'in-progress'))).toBe(true)
    expect(fs.readFileSync(path.join(root, '.update-tmp', 'backup', 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v1')
  })

  test('directory at bin/node is treated as missing in both unmarked backup check and package validation', () => {
    const root = makeTempDir('risu-updater-nodedir-')
    createFakeInstall(root, { platform: 'linux', version: 'v1.0.0', withBin: false, withServer: true, withCert: true })
    const nodeRel = getBundledNodeRelPath('linux')
    fs.mkdirSync(path.join(root, nodeRel), { recursive: true })
    const backupDir = path.join(root, '.update-tmp', 'backup')
    writeFile(path.join(backupDir, nodeRel), 'only-node-copy')

    const backupRes = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
    })
    expect(backupRes.status).not.toBe(0)
    expect(backupRes.stderr).toContain(backupDir)
    expect(backupRes.stderr).toContain(nodeRel)
    expect(fs.readFileSync(path.join(backupDir, nodeRel), 'utf-8')).toBe('only-node-copy')

    // Package with a directory at bin/node must also be rejected before replacement
    const pkgRoot = makeTempDir('risu-updater-pkgdir-')
    createFakeInstall(pkgRoot, { platform: 'linux', version: 'v1.0.0' })
    const work = makeTempDir('risu-updater-dirarchive-')
    const stage = path.join(work, 'pkg')
    writeFile(path.join(stage, 'package.json'), JSON.stringify({ name: 'pocketrisu', version: '1.1.0' }))
    writeFile(path.join(stage, 'dist', 'index.html'), '<html>v2</html>')
    writeFile(path.join(stage, 'server', 'node', 'server.cjs'), 'server-v2')
    fs.mkdirSync(path.join(stage, 'bin', 'node'), { recursive: true })
    const assetName = `PocketRisu-v1.1.0-${getExpectedSuffix('linux')}.tar.gz`
    const archivePath = path.join(work, assetName)
    execFileSync('tar', ['-czf', archivePath, '-C', stage, '.'])

    const pkgRes = runUpdater(pkgRoot, {
      platform: 'linux',
      archivePath,
      assetName,
    })
    expect(pkgRes.status).not.toBe(0)
    expect(pkgRes.stderr).toContain(nodeRel)
    expect(fs.readFileSync(path.join(pkgRoot, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')
    expect(fs.readFileSync(path.join(pkgRoot, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v1')
  })

  test('unmarked backup is preserved on POSIX when live bin/node lacks execute permission', () => {
    const root = makeTempDir('risu-updater-noexec-live-')
    createFakeInstall(root, { platform: 'linux', version: 'v1.0.0', withBin: true, withServer: true, withCert: true })
    const nodeRel = getBundledNodeRelPath('linux')
    const liveNode = path.join(root, nodeRel)
    const backupDir = path.join(root, '.update-tmp', 'backup')
    const backupNode = path.join(backupDir, nodeRel)
    writeFile(backupNode, 'runnable-backup-node')
    if (process.platform !== 'win32') {
      fs.chmodSync(liveNode, 0o644)
      fs.chmodSync(backupNode, 0o755)
    }

    const res = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
      downloadStatus: 503,
      nonExecPaths: process.platform === 'win32' ? [liveNode] : undefined,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(backupDir)
    expect(res.stderr).toContain(nodeRel)
    expect(res.stderr).toContain('not executable')
    expect(fs.readFileSync(backupNode, 'utf-8')).toBe('runnable-backup-node')
  })

  test('package with non-executable bin/node on POSIX is rejected before replacing live files or bumping version', () => {
    const root = makeTempDir('risu-updater-noexec-pkg-')
    createFakeInstall(root, {
      platform: 'linux',
      version: 'v1.0.0',
      serverContent: 'server-v1',
      distContent: '<html>v1</html>',
      binContent: 'node-v1',
    })
    const { archivePath, assetName } = createUpdateArchive('linux', 'v1.1.0', {
      serverContent: 'server-v2',
      distContent: '<html>v2</html>',
      binContent: 'node-v2',
    })
    if (process.platform !== 'win32') {
      // Rewrite archive with mode 0644 on bin/node
      const work = makeTempDir('risu-updater-noexec-tar-')
      execFileSync('tar', ['-xzf', archivePath, '-C', work])
      fs.chmodSync(path.join(work, 'bin', 'node'), 0o644)
      execFileSync('tar', ['-czf', archivePath, '-C', work, '.'])
    }
    const extractedNode = path.join(root, '.update-tmp', 'extracted', 'bin', 'node')
    const res = runUpdater(root, {
      platform: 'linux',
      archivePath,
      assetName,
      nonExecPaths: process.platform === 'win32' ? [extractedNode] : undefined,
    })
    expect(res.status).not.toBe(0)
    expect(res.stderr).toContain(path.join('bin', 'node'))
    expect(res.stderr).toContain('not executable')
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.0.0')
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v1')
    expect(fs.readFileSync(path.join(root, 'dist', 'index.html'), 'utf-8')).toBe('<html>v1</html>')
    expect(fs.readFileSync(path.join(root, 'bin', 'node'), 'utf-8')).toBe('node-v1')
    expect(fs.existsSync(path.join(root, '.update-tmp', 'in-progress'))).toBe(false)
  })

  test('unmarked backup is preserved when live bin/node symlink resolves inside .update-tmp/backup (direct or nested)', () => {
    const root = makeTempDir('risu-updater-symlink-inside-')
    createFakeInstall(root, { platform: 'linux', version: 'v1.0.0', withBin: false, withServer: true, withCert: true })
    const nodeRel = getBundledNodeRelPath('linux')
    const liveNode = path.join(root, nodeRel)
    const backupDir = path.join(root, '.update-tmp', 'backup')
    const backupNode = path.join(backupDir, nodeRel)
    writeFile(backupNode, 'only-node-in-backup')
    if (process.platform !== 'win32') {
      fs.chmodSync(backupNode, 0o755)
    }

    // Relative symlink: bin/node -> ../.update-tmp/backup/bin/node
    // On Windows without Developer Mode, file symlinks return EPERM; fall back to preload simulation.
    const directTarget = path.join('..', '.update-tmp', 'backup', 'bin', 'node')
    const usedRealDirect = tryCreateFileSymlink(directTarget, liveNode)
    const directRes = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
      downloadStatus: 503,
      symlinks: usedRealDirect ? undefined : { [liveNode]: directTarget },
    })
    expect(directRes.status).not.toBe(0)
    expect(directRes.stderr).toContain(backupDir)
    expect(directRes.stderr).toContain(nodeRel)
    expect(directRes.stderr).toContain('resolves inside')
    expect(fs.readFileSync(backupNode, 'utf-8')).toBe('only-node-in-backup')
    if (usedRealDirect) {
      expect(fs.readFileSync(liveNode, 'utf-8')).toBe('only-node-in-backup')
    }

    // Nested symlink chain: bin/node -> node-hop -> ../.update-tmp/backup/bin/node
    const hopPath = path.join(root, 'bin', 'node-hop')
    if (usedRealDirect) {
      fs.unlinkSync(liveNode)
    }
    const usedRealHop = usedRealDirect && tryCreateFileSymlink(directTarget, hopPath)
    const usedRealNested = usedRealHop && tryCreateFileSymlink('node-hop', liveNode)
    const nestedRes = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
      downloadStatus: 503,
      symlinks: usedRealNested ? undefined : { [liveNode]: 'node-hop', [hopPath]: directTarget },
    })
    expect(nestedRes.status).not.toBe(0)
    expect(nestedRes.stderr).toContain(backupDir)
    expect(nestedRes.stderr).toContain('resolves inside')
    expect(fs.readFileSync(backupNode, 'utf-8')).toBe('only-node-in-backup')
    if (usedRealNested) {
      expect(fs.readFileSync(liveNode, 'utf-8')).toBe('only-node-in-backup')
    }
  })

  test('live bin/node symlink outside .update-tmp (including prefix-similar sibling) allows stale backup cleanup', () => {
    const root = makeTempDir('risu-updater-symlink-outside-')
    createFakeInstall(root, { platform: 'linux', version: 'v1.0.0', withBin: false, withServer: true, withCert: true })
    const nodeRel = getBundledNodeRelPath('linux')
    const liveNode = path.join(root, nodeRel)
    const backupDir = path.join(root, '.update-tmp', 'backup')
    const backupNode = path.join(backupDir, nodeRel)
    writeFile(backupNode, 'stale-backup-node')
    // Prefix-similar sibling directory: .update-tmp-external must NOT match .update-tmp
    const externalDir = path.join(root, '.update-tmp-external')
    const externalNode = path.join(externalDir, 'node')
    writeFile(externalNode, 'external-node')
    if (process.platform !== 'win32') {
      fs.chmodSync(backupNode, 0o755)
      fs.chmodSync(externalNode, 0o755)
    }

    const externalTarget = path.join('..', '.update-tmp-external', 'node')
    const usedReal = tryCreateFileSymlink(externalTarget, liveNode)
    const res = runUpdater(root, {
      platform: 'linux',
      failDownload: true,
      downloadStatus: 503,
      symlinks: usedReal ? undefined : { [liveNode]: externalTarget },
    })
    expect(res.status).not.toBe(0)
    expect(fs.existsSync(backupDir)).toBe(false)
    expect(fs.readFileSync(externalNode, 'utf-8')).toBe('external-node')
    if (usedReal) {
      expect(fs.readFileSync(liveNode, 'utf-8')).toBe('external-node')
    }
  })

  test('real directory symlink/junction for bin/ enforces backup containment and allows outside sibling', () => {
    const linkType = process.platform === 'win32' ? 'junction' : 'dir'
    // 1. Inside .update-tmp/backup (uppercase on Windows to verify case-insensitive matching)
    const insideRoot = makeTempDir('risu-updater-junction-in-')
    createFakeInstall(insideRoot, { platform: process.platform, version: 'v1.0.0', withBin: false, withServer: true, withCert: true })
    fs.rmSync(path.join(insideRoot, 'bin'), { recursive: true, force: true })
    const nodeRel = getBundledNodeRelPath(process.platform)
    const backupDir = path.join(insideRoot, '.update-tmp', 'backup')
    const backupBin = path.join(backupDir, 'bin')
    const backupNode = path.join(backupDir, nodeRel)
    writeFile(backupNode, 'junction-backup-node')
    if (process.platform !== 'win32') {
      fs.chmodSync(backupNode, 0o755)
    }
    const junctionTarget = process.platform === 'win32'
      ? path.join(insideRoot, '.UPDATE-TMP', 'BACKUP', 'bin')
      : backupBin
    fs.symlinkSync(junctionTarget, path.join(insideRoot, 'bin'), linkType)
    const insideRes = runUpdater(insideRoot, {
      platform: process.platform,
      failDownload: true,
      downloadStatus: 503,
    })
    expect(insideRes.status).not.toBe(0)
    expect(insideRes.stderr).toContain(backupDir)
    expect(insideRes.stderr).toContain('resolves inside')
    expect(fs.readFileSync(backupNode, 'utf-8')).toBe('junction-backup-node')
    expect(fs.readFileSync(path.join(insideRoot, nodeRel), 'utf-8')).toBe('junction-backup-node')

    // 2. Outside .update-tmp (prefix-similar sibling .update-tmp-external)
    const outsideRoot = makeTempDir('risu-updater-junction-out-')
    createFakeInstall(outsideRoot, { platform: process.platform, version: 'v1.0.0', withBin: false, withServer: true, withCert: true })
    fs.rmSync(path.join(outsideRoot, 'bin'), { recursive: true, force: true })
    const outBackupDir = path.join(outsideRoot, '.update-tmp', 'backup')
    const outBackupNode = path.join(outBackupDir, nodeRel)
    writeFile(outBackupNode, 'stale-backup-node')
    const extBin = path.join(outsideRoot, '.update-tmp-external')
    const extNode = path.join(extBin, path.basename(nodeRel))
    writeFile(extNode, 'external-junction-node')
    if (process.platform !== 'win32') {
      fs.chmodSync(outBackupNode, 0o755)
      fs.chmodSync(extNode, 0o755)
    }
    fs.symlinkSync(extBin, path.join(outsideRoot, 'bin'), linkType)
    const outsideRes = runUpdater(outsideRoot, {
      platform: process.platform,
      failDownload: true,
      downloadStatus: 503,
    })
    expect(outsideRes.status).not.toBe(0)
    expect(fs.existsSync(outBackupDir)).toBe(false)
    expect(fs.readFileSync(extNode, 'utf-8')).toBe('external-junction-node')
    expect(fs.readFileSync(path.join(outsideRoot, nodeRel), 'utf-8')).toBe('external-junction-node')
  })

  test('non-executable live bin/node with identical bytes is not skipped during update replacement', () => {
    const root = makeTempDir('risu-updater-repair-exec-')
    createFakeInstall(root, {
      platform: 'linux',
      version: 'v1.0.0',
      serverContent: 'server-v1',
      distContent: '<html>v1</html>',
      binContent: 'same-node-bytes',
    })
    const liveNode = path.join(root, 'bin', 'node')
    const { archivePath, assetName } = createUpdateArchive('linux', 'v1.1.0', {
      serverContent: 'server-v2',
      distContent: '<html>v2</html>',
      binContent: 'same-node-bytes',
    })
    if (process.platform !== 'win32') {
      fs.chmodSync(liveNode, 0o644)
      const work = makeTempDir('risu-updater-exec-tar-')
      execFileSync('tar', ['-xzf', archivePath, '-C', work])
      fs.chmodSync(path.join(work, 'bin', 'node'), 0o755)
      execFileSync('tar', ['-czf', archivePath, '-C', work, '.'])
    }
    const res = runUpdater(root, {
      platform: 'linux',
      archivePath,
      assetName,
      nonExecPaths: process.platform === 'win32' ? [liveNode] : undefined,
    })
    expect(res.status).toBe(0)
    expect(res.stdout).not.toContain('skipping bin/ replacement')
    expect(fs.readFileSync(path.join(root, '.installed-version'), 'utf-8').trim()).toBe('v1.1.0')
    expect(fs.readFileSync(path.join(root, 'server', 'node', 'server.cjs'), 'utf-8')).toBe('server-v2')
  })
})
