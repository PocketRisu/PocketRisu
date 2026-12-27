import { afterEach, describe, expect, test, vi } from 'vitest'
import { once } from 'node:events'
import Database from 'better-sqlite3'
import { cp, mkdir, readFile, readdir, rename, rm, symlink, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'
import { createSeedBackup } from './helpers/seed.js'
import { decodeBackup } from './helpers/decode.js'
import { encodeBackup } from './helpers/encode.js'
import { normalizeBackup } from './helpers/normalize.js'

const servers: ServerHandle[] = []
afterEach(async () => {
  await Promise.all(servers.splice(0).map(server => server.cleanup()))
})

async function start(previous?: ServerHandle) {
  const preload = fileURLToPath(new URL('./helpers/fail-import-swap-preload.cjs', import.meta.url))
  const server = await spawnServer({
    env: { NODE_OPTIONS: `--require ${JSON.stringify(preload)}` },
    seedSave: previous && (dir => cp(path.join(previous.cwd, 'save'), dir, { recursive: true })),
  })
  servers.push(server)
  return { server, client: await createClient(server.port, server.password) }
}

async function startAfterShutdown(server: ServerHandle) {
  const stopped = once(server.child, 'exit')
  server.child.kill('SIGTERM')
  await stopped
  return start(server)
}

// The two backups deliberately reuse the same keys and file names.
function backup(version: number) {
  return Buffer.concat([
    createSeedBackup({ characterCount: version, pluginCustomStorage: { version } }),
    encodeBackup([
      { name: 'avatar.png', data: Buffer.from(`avatar-${version}`) },
      { name: 'inlay/picture.png', data: Buffer.from(`image-${version}`) },
      { name: 'inlay_sidecar/picture', data: Buffer.from(JSON.stringify({ ext: 'png', name: `picture-${version}`, type: 'image' })) },
      { name: 'inlay_meta/picture', data: Buffer.from(JSON.stringify({ version })) },
    ]),
  ])
}

function expectBackup(exported: Buffer, version: number) {
  const { raw, normalized } = normalizeBackup(exported)
  const entries = new Map(decodeBackup(exported).map(e => [e.name, e.data.toString()]))
  expect({
    characters: normalized.characterCount,
    plugin: raw.pluginCustomStorage,
    avatar: entries.get('avatar.png'),
    inlay: entries.get('inlay/picture.png'),
    name: JSON.parse(entries.get('inlay_sidecar/picture')!).name,
    metadata: JSON.parse(entries.get('inlay_meta/picture')!),
  }).toEqual({
    characters: version, plugin: { version }, avatar: `avatar-${version}`,
    inlay: `image-${version}`, name: `picture-${version}`, metadata: { version },
  })
}

async function expectVersion(client: RisuClient, version: number) {
  expectBackup(await client.exportBackup(), version)
}

async function saveOnServer(client: RisuClient, server: ServerHandle) {
  const response = await client.fetch('/api/backup/server/save', { method: 'POST' })
  const result = JSON.parse((await response.text()).trim().split('\n').at(-1)!)
  expect(result).toMatchObject({ type: 'done', ok: true })
  return readFile(path.join(server.cwd, 'backups', result.filename))
}

function writeAsOldTab(client: RisuClient) {
  return client.fetch('/api/write', {
    method: 'POST',
    headers: {
      'x-session-id': 'original-tab', 'x-user-active': '1', 'content-type': 'application/octet-stream',
      'file-path': Buffer.from('test/tab').toString('hex'),
    },
    body: new Uint8Array([1]),
  })
}

async function seed() {
  const { server, client } = await start()
  expect((await client.importBackup(backup(1))).ok).toBe(true)
  await expectVersion(client, 1)
  const session = await client.fetch('/api/session', { method: 'POST', headers: { 'x-session-id': 'original-tab' } })
  const cookie = session.headers.get('set-cookie')!.split(';')[0]
  expect((await writeAsOldTab(client)).status).toBe(200)
  return { server, client, cookie, flag: path.join(server.cwd, 'fail-import-swap') }
}

async function expectClean(server: ServerHandle) {
  const save = path.join(server.cwd, 'save')
  expect((await readdir(save)).filter(file => file.startsWith('inlays_import_'))).toEqual([])
  const db = new Database(path.join(save, 'risuai.db'), { readonly: true })
  try {
    expect(db.prepare('SELECT * FROM backup_import_inlays').all()).toEqual([])
    expect(db.prepare("SELECT name FROM sqlite_master WHERE name = 'backup_import_kv_staging'").get()).toBeUndefined()
  } finally {
    db.close()
  }
}

describe('backup database and filesystem inlays', () => {
  test.each([
    ['marker', 'injected inlay swap failure'],
    ['move-old', 'injected rename failure'],
    ['install', 'injected rename failure'],
    ['commit', 'FOREIGN KEY constraint failed'],
  ])('%s failure keeps the original data and writer, then retries cleanly', async (action, error) => {
    const { server, client, flag } = await seed()
    await writeFile(flag, action)
    expect((await client.importBackup(backup(2))).error).toContain(error)
    await expectVersion(client, 1)
    expect((await writeAsOldTab(client)).status).toBe(200)
    await expectClean(server)

    await rm(flag)
    expect((await client.importBackup(backup(2))).ok).toBe(true)
    await expectVersion(client, 2)
    expect((await writeAsOldTab(client)).status).toBe(423)
    await expectClean(server)
  })

  test.each([
    ['stop-between-renames', 1],
    ['stop-before-commit', 1],
    ['stop-after-commit', 2],
  ] as const)('%s recovers the matching inlays before serving requests', async (action, version) => {
    const { server, client, flag } = await seed()
    await writeFile(flag, action)
    // Reach the staging-table threshold before killing the server.
    const bulk = encodeBackup(Array.from({ length: 5000 }, (_, i) => ({ name: `bulk-${i}`, data: Buffer.from('x') })))
    const stopped = once(server.child, 'exit')
    await expect(client.importBackup(Buffer.concat([bulk, backup(2)]))).rejects.toThrow()
    expect((await stopped)[1]).toBe('SIGKILL')

    const restarted = await start(server)
    await expectVersion(restarted.client, version)
    expect((await writeAsOldTab(restarted.client)).status).toBe(version === 1 ? 200 : 423)
    await expectClean(restarted.server)
    expect((await restarted.client.importBackup(backup(3))).ok).toBe(true)
    await expectVersion(restarted.client, 3)
  })

  test('a failed rollback keeps the only copy and blocks access until restart', async () => {
    const { server, client, flag } = await seed()
    await writeFile(flag, 'rollback')
    expect((await client.importBackup(backup(2))).error).toContain('recovery is incomplete')
    expect((await client.fetch('/api/backup/export')).status).toBe(503)
    expect((await writeAsOldTab(client)).status).toBe(503)
    expect((await client.fetch('/api/backup/import', { method: 'POST' })).status).toBe(503)
    const restarted = await startAfterShutdown(server)
    await expectVersion(restarted.client, 1)
    await expectClean(restarted.server)
  })

  test('cleanup failure after commit reports success and retries cleanup on boot', async () => {
    const { server, client, flag } = await seed()
    await writeFile(flag, 'cleanup')
    expect((await client.importBackup(backup(2))).ok).toBe(true)
    await expectVersion(client, 2)
    const restarted = await startAfterShutdown(server)
    await expectVersion(restarted.client, 2)
    await expectClean(restarted.server)
  })

  test('immutable asset URLs change only on a committed restore, including across restarts', async () => {
    const { server, client, flag } = await seed()
    const version = async (c: RisuClient) => {
      const session = await c.fetch('/api/session', { method: 'POST' })
      const value = session.headers.get('x-asset-version')
      expect(value).toMatch(/^[a-f0-9]{32}$/)
      return value
    }
    const original = await version(client)
    await writeFile(flag, 'commit')
    expect((await client.importBackup(backup(2))).error).toContain('FOREIGN KEY')
    expect(await version(client)).toBe(original)
    await rm(flag)
    expect((await client.importBackup(backup(2))).ok).toBe(true)
    const installed = await version(client)
    expect(installed).not.toBe(original)
    const restarted = await startAfterShutdown(server)
    expect(await version(restarted.client)).toBe(installed)
  })

  test('server-file restore reports a failed install over NDJSON and can be retried', async () => {
    const { server, client, flag } = await seed()
    const filename = 'risu-backup-123.bin'
    await writeFile(path.join(server.cwd, 'backups', filename), backup(2))
    const restore = async () => {
      const response = await client.fetch('/api/backup/server/restore', {
        method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ filename }),
      })
      return JSON.parse((await response.text()).trim().split('\n').at(-1)!)
    }
    await writeFile(flag, 'install')
    expect(await restore()).toMatchObject({ type: 'error', message: 'injected rename failure' })
    await expectVersion(client, 1)
    await rm(flag)
    expect(await restore()).toMatchObject({ type: 'done', ok: true })
    await expectVersion(client, 2)
  })

  test.each(['download', 'server'])('%s export cannot span a restore and mix versions', async (mode) => {
    const { server, client, flag } = await seed()
    await writeFile(flag, 'pause-export')
    const exporting = mode === 'download' ? client.exportBackup() : saveOnServer(client, server)
    try {
      await vi.waitFor(() => readFile(path.join(server.cwd, 'export-reading-inlay')), { timeout: 3000 })
      await expect(client.importBackup(backup(2))).rejects.toThrow('Wait for the current backup')
      for (const url of ['/api/backup/import', '/api/backup/server/restore']) {
        expect((await client.fetch(url, { method: 'POST' })).status).toBe(409)
      }
    } finally {
      await rm(flag)
    }
    expectBackup(await exporting, 1)
    await expectVersion(client, 1)
    expect((await client.importBackup(backup(2))).ok).toBe(true)
    await expectVersion(client, 2)
  })

  test.each(['download', 'server'])('aborting a %s export before headers releases the restore lock', async (mode) => {
    const { server, client, flag } = await seed()
    await writeFile(flag, 'pause-scan')
    const controller = new AbortController()
    const download = mode === 'download'
      ? client.fetch('/api/backup/export', { signal: controller.signal })
      : client.fetch('/api/backup/server/save', { method: 'POST', signal: controller.signal })
    try {
      await vi.waitFor(() => readFile(path.join(server.cwd, 'export-scanning')), { timeout: 3000 })
      controller.abort()
      await expect(download).rejects.toMatchObject({ name: 'AbortError' })
      // The unfinished scan still owns the files even after the socket closes.
      await expect(client.importBackup(backup(2))).rejects.toThrow('Wait for the current backup')
    } finally {
      await rm(flag)
    }
    await vi.waitFor(async () => {
      expect((await client.fetch('/api/backup/import/prepare', { method: 'POST' })).status).toBe(200)
    }, { timeout: 2000 })
    expect(await readdir(path.join(server.cwd, 'backups'))).toEqual([])
    expect((await client.importBackup(backup(2))).ok).toBe(true)
    await expectVersion(client, 2)
  })

  test('new exports and out-of-queue inlay changes wait for a restore', async () => {
    const { server, client, flag, cookie } = await seed()
    await writeFile(flag, 'pause-import')
    const importing = client.importBackup(backup(2))
    try {
      await vi.waitFor(() => readFile(path.join(server.cwd, 'import-prepared')), { timeout: 3000 })
      expect((await client.fetch('/api/backup/export')).status).toBe(409)
      expect((await client.fetch('/api/backup/server/save', { method: 'POST' })).status).toBe(409)
      expect((await client.fetch('/api/inlays/compress', { method: 'POST', headers: { cookie } })).status).toBe(409)
      for (const key of ['inlay/picture', 'inlay_info/picture']) {
        const headers = { 'file-path': Buffer.from(key).toString('hex') }
        expect((await client.fetch('/api/remove', { headers })).status).toBe(409)
      }
    } finally {
      await rm(flag)
    }
    expect((await importing).ok).toBe(true)
    await expectVersion(client, 2)
  })

  test('a lost connection releases a waiting page only after the restore finishes', async () => {
    const { server, client, flag } = await seed()
    await writeFile(flag, 'pause-import')
    const controller = new AbortController()
    const importing = client.fetch('/api/backup/import', {
      method: 'POST', headers: { 'content-type': 'application/x-risu-backup', 'x-session-id': 'original-tab' },
      body: new Uint8Array(backup(2)), signal: controller.signal,
    })
    await vi.waitFor(() => readFile(path.join(server.cwd, 'import-prepared')), { timeout: 3000 })
    controller.abort()
    await expect(importing).rejects.toMatchObject({ name: 'AbortError' })
    const headers = { 'x-session-id': 'new-page' }
    const boot = client.fetch('/api/session', { method: 'POST', headers, signal: AbortSignal.timeout(4000) })
    try {
      await vi.waitFor(() => readFile(path.join(server.cwd, 'boot-waiting')), { timeout: 3000 })
    } finally {
      await rm(flag)
    }
    expect((await boot).ok).toBe(true)
    await expectVersion(client, 2)
    expect((await writeAsOldTab(client)).status).toBe(423)
    expect((await client.fetch('/api/write', {
      method: 'POST', headers: {
        ...headers, 'content-type': 'application/octet-stream', 'file-path': Buffer.from('test/new-page').toString('hex'),
      },
      body: new Uint8Array([2]),
    })).status).toBe(200)
  })

  test('a write from the old tab cannot queue behind the restore and overwrite new inlays', async () => {
    const { server, client, flag } = await seed()
    const waitFor = (name: string) => vi.waitFor(() => readFile(path.join(server.cwd, name)), { timeout: 3000 })
    const writeInfo = (id: string) => client.fetch('/api/write', {
      method: 'POST',
      signal: AbortSignal.timeout(5000),
      headers: {
        'file-path': Buffer.from(`inlay_info/${id}`).toString('hex'),
        'x-session-id': 'original-tab', 'content-type': 'application/octet-stream',
      },
      body: new Uint8Array(Buffer.from(JSON.stringify({ ext: 'png', name: 'from-old-tab' }))),
    })
    const hold = path.join(server.cwd, 'hold-write')
    await writeFile(hold, '')
    await writeFile(flag, 'pause-import')
    const importing = client.importBackup(backup(2))
    await waitFor('import-prepared')
    const slow = writeInfo('slow')
    await waitFor('write-in-queue')
    await rm(flag)
    await waitFor('import-queued')
    try {
      // The late write must be refused before it can join the queue.
      expect((await writeInfo('picture')).status).toBe(503)
    } finally {
      await rm(hold)
    }
    expect((await slow).status).toBe(200)
    expect((await importing).ok).toBe(true)
    await expectVersion(client, 2)
  })

  test('restore never replaces a symlink to an external inlay directory', async () => {
    const { server, client } = await seed()
    const live = path.join(server.cwd, 'save', 'inlays')
    const target = path.join(server.cwd, 'external')
    await rename(live, target)
    await symlink(target, live, 'junction')
    await expect(client.importBackup(backup(2))).rejects.toThrow('inlay directory')
    expect(await readFile(path.join(target, 'picture.png'), 'utf8')).toBe('image-1')
    await expectVersion(client, 1)
  })

  test('a failed retry cannot discard an unrecognized backup from an interrupted import', async () => {
    const { server, client } = await start()
    expect((await client.importBackup(backup(1))).ok).toBe(true)
    const previous = path.join(server.cwd, 'save', 'inlays_import_backup')
    await mkdir(previous)
    await writeFile(path.join(previous, 'only.png'), 'only copy')
    const invalid = encodeBackup([{ name: 'avatar.png', data: Buffer.from('invalid') }])
    await expect(client.importBackup(invalid)).rejects.toThrow('inlays_import_backup')
    // A caller that skips preflight must hit the same guard.
    const direct = await client.fetch('/api/backup/import', {
      method: 'POST', headers: { 'content-type': 'application/x-risu-backup' }, body: new Uint8Array(invalid),
    })
    expect(direct.ok).toBe(false)
    expect(await direct.text()).toContain('inlays_import_backup')
    expect(await readFile(path.join(previous, 'only.png'), 'utf8')).toBe('only copy')
    await expectVersion(client, 1)
  })
})
