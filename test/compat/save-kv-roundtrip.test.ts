import { afterEach, describe, expect, test } from 'vitest'
import { createRequire } from 'node:module'
import { cp, writeFile } from 'node:fs/promises'
import path from 'node:path'
import { gzipSync, gunzipSync, zipSync } from 'fflate'
import { createClient, type RisuClient } from './helpers/client.js'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { decodeBackup } from './helpers/decode.js'
import { encodeBackupEntry } from './helpers/encode.js'
import { createSeedBackup } from './helpers/seed.js'

const require = createRequire(import.meta.url)
const utils = require('../../server/node/utils.cjs') as typeof import('../../server/node/utils.cjs')
const magic = Buffer.from('RISUSAVE\0')
const dbKey = Buffer.from('database/database.bin').toString('hex')
const servers: ServerHandle[] = []
afterEach(async () => {
  await Promise.all(servers.splice(0).map(server => server.cleanup()))
})

async function start(seedSave?: (directory: string) => Promise<void>) {
  const server = await spawnServer({ seedSave })
  servers.push(server)
  return createClient(server.port, server.password)
}

// Encode and inspect the upstream framing independently of the server implementation.
function block(type: number, name: string, data: unknown, compressed = true) {
  const n = Buffer.from(name)
  const json = Buffer.from(JSON.stringify(data))
  const payload = compressed ? Buffer.from(gzipSync(json)) : json
  const header = Buffer.alloc(7 + n.length)
  header.set([type, +compressed, n.length])
  n.copy(header, 3)
  header.writeUInt32LE(payload.length, n.length + 3)
  return Buffer.concat([header, payload])
}

const kv1 = block(12, 'kv:리뷰', { version: 1, entries: [
  { k: 'a', v: { nested: [false, 0, null, '한글'] } }, { k: '2', v: 'two' }, { k: '__proto__', v: true },
] })
const kv2 = block(12, 'kv:other', { version: 1, entries: [{ k: 'a', v: 3 }] }, false)
const character = { chaId: 'a', name: 'Alice', type: 'character', chats: [
  { name: 'Chat', message: [{ role: 'char', data: 'Hello' }] }, // missing id forces a first-load rewrite
] }
function source(kv = [kv1, kv2]) {
  return Buffer.concat([
    magic, block(1, 'root', { username: 'original', characterOrder: ['a'] }),
    block(2, 'a', character), block(11, 'plugin', { 'plugin/a': { keep: true } }), ...kv,
  ])
}

function readKv(data: Buffer) {
  const result: Buffer[] = []
  if (!data.subarray(0, magic.length).equals(magic)) return result
  for (let offset = magic.length; offset < data.length;) {
    const start = offset
    const nameEnd = start + 3 + data[start + 2]
    offset = nameEnd + 4 + data.readUInt32LE(nameEnd)
    expect(offset).toBeLessThanOrEqual(data.length)
    if (data[start] !== 12) continue
    const raw = data.subarray(nameEnd + 4, offset)
    const json = data[start + 1] ? gunzipSync(raw) : raw
    expect(JSON.parse(Buffer.from(json).toString()).entries).toBeInstanceOf(Array)
    result.push(data.subarray(start, offset))
  }
  return result
}

const backup = (bytes: Buffer) => encodeBackupEntry('database.risudat', bytes)
async function exported(client: RisuClient, query = '') {
  const response = await client.fetch('/api/backup/export' + query)
  expect(response.status).toBe(200)
  const entries = decodeBackup(Buffer.from(await response.arrayBuffer()))
  expect(entries.filter(e => e.name.startsWith('kv:'))).toEqual([])
  return entries.find(e => e.name === 'database.risudat')!.data
}

async function read(client: RisuClient) {
  const res = await client.fetch('/api/read', { headers: { 'file-path': dbKey } })
  expect(res.status).toBe(200)
  const data = Buffer.from(await res.arrayBuffer())
  expect(readKv(data)).toEqual([])
  return utils.normalizeJSON(await utils.decodeRisuSave(data)) as any
}

describe('upstream SaveKV follows the database, outside the client DB and plugin store', () => {
  test('keeps opaque blocks on migration, patch, full write, restart and a second .bin import', async () => {
    const c = await start()
    expect((await c.importBackup(backup(source()))).ok).toBe(true)
    const db = await read(c)
    expect(db.pluginCustomStorage).toEqual({})
    const frames = await c.fetch('/api/backup/export/save-kv')
    expect(frames.status).toBe(200)
    expect(frames.headers.get('x-save-kv-bytes')).toBe(String(kv1.length + kv2.length))
    expect(frames.headers.get('cache-control')).toContain('no-store')
    expect(Buffer.from(await frames.arrayBuffer())).toEqual(Buffer.concat([kv1, kv2]))
    expect(db).not.toHaveProperty('kv:리뷰')
    expect(readKv(await exported(c))).toEqual([kv1, kv2])
    const patch = await c.fetch('/api/patch', {
      method: 'POST', headers: { 'file-path': dbKey, 'content-type': 'application/json' },
      body: JSON.stringify({ expectedHash: utils.calculateHash(db).toString(16),
        patch: [{ op: 'replace', path: '/username', value: 'edited' }] }),
    })
    expect(patch.status).toBe(200)
    const edited = await exported(c, '?target=upstream')
    expect(readKv(edited)).toEqual([kv1, kv2])
    expect(await utils.decodeRisuSave(edited)).toMatchObject({
      username: 'edited', characters: [{ chaId: 'a', chats: [{ id: expect.any(String), message: [{ data: 'Hello' }] }] }],
      pluginCustomStorage: { 'plugin/a': { keep: true } },
    })
    const full = await c.fetch('/api/write', {
      method: 'POST', headers: { 'file-path': dbKey, 'content-type': 'application/octet-stream' },
      body: new Uint8Array(utils.encodeRisuSaveLegacy({ ...await read(c), username: 'full' })),
    })
    expect(full.status).toBe(200)
    const first = servers[0]
    const stopped = new Promise(resolve => first.child.once('exit', resolve))
    first.child.kill('SIGTERM')
    await stopped
    const restart = await start(directory => cp(path.join(first.cwd, 'save'), directory, { recursive: true }))
    expect((await read(restart)).username).toBe('full')
    const second = await start()
    expect((await second.importBackup(await restart.exportBackup())).ok).toBe(true)
    const again = await exported(second)
    expect(readKv(again)).toEqual([kv1, kv2])
    expect((await utils.decodeRisuSave(again) as any).username).toBe('full')
    expect(readKv(await exported(second, '?mode=settings'))).toEqual([])
  })

  test('keeps SaveKV across remote migration, deactivation, and server-side .bin creation', async () => {
    const c = await start(async directory => {
      await writeFile(path.join(directory, dbKey), Buffer.concat([
        magic, block(1, 'root', { username: 'remote', characterOrder: ['a'] }),
        block(6, 'a', { v: 1, type: 2, name: 'a' }), kv1,
      ]))
      await writeFile(path.join(directory, Buffer.from('remotes/a.local.bin').toString('hex')), JSON.stringify(character))
    })
    const db = await read(c)
    expect(db.characters[0].chaId).toBe('a')
    const archive = await c.fetch('/api/characters/a/archive', { method: 'POST' })
    expect(archive.status).toBe(200)
    const { stub } = await archive.json()
    const move = await c.fetch('/api/patch', {
      method: 'POST', headers: { 'file-path': dbKey, 'content-type': 'application/json' },
      body: JSON.stringify({ expectedHash: utils.calculateHash(db).toString(16), patch: [
        { op: 'remove', path: '/characters/0' },
        { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [stub] },
      ] }),
    })
    expect(move.status).toBe(200)
    const saved = await c.fetch('/api/backup/server/save', { method: 'POST' })
    expect(saved.status).toBe(200)
    const done = JSON.parse((await saved.text()).trim().split('\n').at(-1)!)
    expect(done.ok).toBe(true)
    const download = await c.fetch('/api/backup/server/download/' + done.filename)
    expect(download.status).toBe(200)
    const raw = decodeBackup(Buffer.from(await download.arrayBuffer())).find(e => e.name === 'database.risudat')!.data
    expect(readKv(raw)).toEqual([kv1])
    expect(await utils.decodeRisuSave(raw)).toMatchObject({
      characters: [{ chaId: 'a', chats: [{ message: [{ data: 'Hello' }] }] }],
    })
  })

  test('failed imports preserve the old namespaces, replacement clears them, snapshots restore their own bytes', async () => {
    const c = await start()
    expect((await c.importBackup(backup(source([kv1])))).ok).toBe(true)
    const oldPage = { 'x-session-id': 'before-replace' }
    expect((await c.fetch('/api/session', { method: 'POST', headers: oldPage })).status).toBe(200)
    const truncated = source([kv2]).subarray(0, -2)
    expect((await c.importBackup(backup(truncated))).ok).not.toBe(true)
    expect(readKv(await exported(c))).toEqual([kv1])
    expect((await c.importBackup(createSeedBackup({ characterCount: 1 }))).ok).toBe(true)
    expect(readKv(await exported(c))).toEqual([])
    expect((await c.fetch('/api/backup/export/save-kv')).status).toBe(204)
    expect((await c.fetch('/api/backup/export/save-kv', { headers: oldPage })).status).toBe(423)
    const snapshots = (await (await c.fetch('/api/db/snapshots')).json()).snapshots as { key: string, timestamp: number }[]
    const key = snapshots.sort((a, b) => b.timestamp - a.timestamp)[0].key
    const restored = await c.fetch('/api/db/snapshots/restore', {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ key }),
    })
    expect(restored.status).toBe(200)
    expect(readKv(await exported(c))).toEqual([kv1])
    expect((await c.importBackup(backup(source([kv2])))).ok).toBe(true)
    expect(readKv(await exported(c))).toEqual([kv2])
  })

  test('preserves only the last block for duplicate namespaces in copied and zipped saves', async () => {
    const overwritten = block(12, 'kv:리뷰', { version: 1, entries: [{ k: 'gone', v: 0 }] })
    const raw = source([overwritten, kv1])
    const c = await start(directory => writeFile(path.join(directory, dbKey), raw))
    expect((await read(c)).username).toBe('original')
    expect(readKv(await exported(c))).toEqual([kv1])
    const zip = zipSync({ [dbKey]: source([kv2]) })
    const upload = await c.fetch('/api/migrate/save-folder/upload', {
      method: 'POST', headers: { 'content-type': 'application/zip' }, body: new Uint8Array(zip),
    })
    expect(upload.status).toBe(200)
    await read(c)
    expect(readKv(await exported(c))).toEqual([kv2])
  })
})
