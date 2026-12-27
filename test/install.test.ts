// @vitest-environment node
import { execFileSync, spawn } from 'node:child_process'
import { once } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'

// Run the standalone installer offline. Only the download and package commands
// are stubbed. All path checks, renames, removal and restoration run for real.
describe.skipIf(process.platform === 'win32')('install.sh reinstall', () => {
  let root: string
  let app: string
  let keep: string
  let bin: string

  function write(file: string, data: string) {
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, data)
  }

  function stub(name: string, body: string) {
    const file = path.join(bin, name)
    write(file, '#!/bin/sh\nset -eu\n' + body + '\n')
    fs.chmodSync(file, 0o755)
  }

  beforeEach(() => {
    root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'pocketrisu-install-'))
    app = path.join(root, 'my install')
    keep = path.join(root, '.my install-reinstall-keep')
    bin = path.join(root, 'bin')
    write(path.join(root, 'PocketRisu-v2/docs/new'), 'release')
    execFileSync('tar', ['-czf', 'release.tgz', 'PocketRisu-v2'], { cwd: root })
    stub('curl', 'case "$2" in\n' +
      '  */releases/latest) echo \'{"tag_name":"v2"}\' ;;\n' +
      '  */v2.tar.gz) cp "$HOME/release.tgz" "$4" ;;\n' +
      '  *) exit 81 ;;\nesac')
    stub('wget', 'exit 82')
    stub('pnpm', 'exit 0')
    stub('cloudflared', 'exit 0')
    write(path.join(app, 'save/__password'), 'password')
    write(path.join(app, 'backups/risu-backup-10.bin'), 'default')
    write(path.join(app, 'old-release'), 'original')
  })

  afterEach(() => fs.rmSync(root, { recursive: true, force: true }))

  async function install() {
    // Detach so /dev/tty cannot consume input from a developer running Vitest.
    const child = spawn('bash', [path.resolve(__dirname, '../install.sh')], {
      cwd: root,
      detached: true,
      env: {
        HOME: root, TMPDIR: root, RISU_INSTALL_DIR: app,
        PATH: [bin, path.dirname(process.execPath), '/usr/bin', '/bin'].join(path.delimiter),
      },
    })
    let output = ''
    child.stdout.on('data', chunk => { output += chunk })
    child.stderr.on('data', chunk => { output += chunk })
    child.stdin.end('y\nn\n')
    const [code] = await once(child, 'close')
    return { code, output }
  }

  function expectOriginals() {
    expect(fs.readFileSync(path.join(app, 'save/__password'), 'utf8')).toBe('password')
    expect(fs.readFileSync(path.join(app, 'backups/risu-backup-10.bin'), 'utf8')).toBe('default')
    expect(fs.existsSync(keep)).toBe(false)
  }

  async function expectStop(affected: string) {
    const { code, output } = await install()
    expect(code, output).toBe(1)
    expect(output).toContain('Nothing was moved or removed')
    expect(output).toContain(affected)
    expect(fs.readFileSync(path.join(app, 'old-release'), 'utf8')).toBe('original')
    expectOriginals()
  }

  async function expectSuccess() {
    const { code, output } = await install()
    expect(code, output).toBe(0)
    expect(fs.existsSync(path.join(app, 'old-release'))).toBe(false)
    expect(fs.readFileSync(path.join(app, 'docs/new'), 'utf8')).toBe('release')
    expectOriginals()
  }

  test.each(['../profile/risuai.db', 'absolute', 'alias', '../profile/../save/original'])(
    'stops before moving a DB link that depends on a discarded path (%s)', async destination => {
      const db = path.join(app, 'save/risuai.db')
      const target = path.join(app, 'profile/risuai.db')
      write(target, 'database')
      if (destination === 'alias') fs.symlinkSync('../profile/risuai.db', path.join(app, 'save/alias'))
      write(path.join(app, 'save/original'), 'database')
      const link = destination === 'absolute' ? target : destination
      fs.symlinkSync(link, db)
      await expectStop('risuai.db')
      expect(fs.readlinkSync(db)).toBe(link)
      expect(fs.readFileSync(db, 'utf8')).toBe('database')
      expect(fs.readFileSync(target, 'utf8')).toBe('database')
    },
  )

  test.each(['files/main.db', '../../external/main.db', '../backups/main.db'])('retains a safe DB link to %s', async link => {
    const db = path.join(app, 'save/risuai.db')
    write(path.resolve(path.dirname(db), link), 'database')
    fs.symlinkSync(link, db)
    await expectSuccess()
    expect(fs.readlinkSync(db)).toBe(link)
    expect(fs.readFileSync(db, 'utf8')).toBe('database')
  })

  test('checks a link relative to its physical parent in an external save folder', async () => {
    const save = path.join(app, 'save')
    fs.renameSync(save, path.join(root, 'other-save'))
    fs.symlinkSync('../other-save', save)
    write(path.join(app, 'profile/db'), 'original')
    fs.symlinkSync('../my install/profile/db', path.join(save, 'risuai.db'))
    await expectStop('risuai.db')
    expect(fs.readFileSync(path.join(save, 'risuai.db'), 'utf8')).toBe('original')
  })

  test.each(['risuai.db-wal', 'risuai.db-shm', 'risuai.db-journal', 'model-jobs.db', 'logs.db', 'request-logs.db-wal', '__backup_path'])(
    'protects a linked %s inside save', async file => {
      const value = path.join(app, 'backups')
      write(path.join(app, 'profile/data'), value)
      fs.symlinkSync('../profile/data', path.join(app, 'save', file))
      await expectStop(file)
      expect(fs.readFileSync(path.join(app, 'save', file), 'utf8')).toBe(value)
    },
  )

  test('preserves a DB link whose target moves with a former backup folder', async () => {
    const db = path.join(app, 'save/risuai.db')
    write(path.join(app, 'profile/data.db'), 'database')
    write(path.join(app, 'profile/archive/risu-backup-99.bin'), 'previous')
    write(path.join(app, 'save/__backup_path'), path.join(app, 'backups'))
    fs.symlinkSync('../profile/data.db', db)
    await expectSuccess()
    expect(fs.readlinkSync(db)).toBe('../profile/data.db')
    expect(fs.readFileSync(db, 'utf8')).toBe('database')
    expect(fs.readFileSync(path.join(app, 'profile/archive/risu-backup-99.bin'), 'utf8')).toBe('previous')
  })

  test('rejects a temporary release and backup plan inside the old installation', async () => {
    // BSD mktemp can choose the per-user temp directory regardless of TMPDIR.
    stub('mktemp', 'PATH=/usr/bin:/bin exec mktemp -d "$RISU_INSTALL_DIR/tmp.XXXXXXXX"')
    await expectStop('TMPDIR')
  })

  test.each(['second/nightly', 'backups', '../external', ''])(
    'keeps former backup folders when the current marker is "%s"', async current => {
      const old = path.join(app, 'first/nightly/risu-backup-11.bin')
      const hidden = path.join(app, '.my data\\old/2026/risu-backup-12.bin')
      write(old, 'first')
      write(hidden, 'second')
      const dir = path.resolve(app, current || 'backups')
      const latest = path.join(dir, 'risu-backup-13.bin')
      write(latest, 'latest')
      if (current) write(path.join(app, 'save/__backup_path'), dir)
      await expectSuccess()
      expect(fs.readFileSync(old, 'utf8')).toBe('first')
      expect(fs.readFileSync(hidden, 'utf8')).toBe('second')
      expect(fs.readFileSync(latest, 'utf8')).toBe('latest')
    },
  )

  test('does not follow external folders or match unrelated and partial files', async () => {
    const outside = path.join(root, 'external/risu-backup-99.bin')
    write(outside, 'outside')
    const stale = path.join(app, 'stale')
    write(path.join(stale, 'risu-backup-99.bin.tmp'), 'partial')
    write(path.join(stale, 'risu-backup-invalid.bin'), 'unknown')
    fs.symlinkSync(path.dirname(outside), path.join(stale, 'alias'))
    fs.symlinkSync('.', path.join(stale, 'cycle'))
    await expectSuccess()
    expect(fs.existsSync(stale)).toBe(false)
    expect(fs.readFileSync(outside, 'utf8')).toBe('outside')
  })

  test('preserves backup names verbatim and can reinstall again', async () => {
    const direct = path.join(app, 'risu-backup-99.bin')
    const nested = path.join(app, '..archive\n', '하위 폴더', 'risu-backup-101.bin')
    write(direct, 'direct')
    write(nested, 'nested')
    await expectSuccess()
    await expectSuccess()
    expect(fs.readFileSync(direct, 'utf8')).toBe('direct')
    expect(fs.readFileSync(nested, 'utf8')).toBe('nested')
  })

  test.each(['docs', 'dist'])('stops if a former backup conflicts with %s', async top => {
    const old = path.join(app, top, 'nightly/risu-backup-123.bin')
    write(old, 'backup')
    await expectStop(old)
    expect(fs.readFileSync(old, 'utf8')).toBe('backup')
  })

  test('recovers both former and current backups after interruption before release placement', async () => {
    const old = path.join(app, 'first/risu-backup-11.bin')
    const current = path.join(app, 'second/risu-backup-12.bin')
    write(old, 'old backup')
    write(current, 'new backup')
    write(path.join(app, 'save/__backup_path'), path.dirname(current))
    stub('mv', 'if [ "$2" = "$RISU_INSTALL_DIR" ]; then exit 93; fi\nexec /bin/mv "$@"')
    const { code, output } = await install()
    expect(code, output).toBe(93)
    expect(output).toContain(keep)
    fs.unlinkSync(path.join(bin, 'mv'))
    await expectSuccess()
    expect(fs.readFileSync(old, 'utf8')).toBe('old backup')
    expect(fs.readFileSync(current, 'utf8')).toBe('new backup')
  })
})
