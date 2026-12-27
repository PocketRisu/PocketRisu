/**
 * Compatibility E2E tests for Character Manager stats projections
 * (`GET /api/db/stats/characters?view=activity|size`), canonical activity
 * invariance across stub/hydrated/restart/deactivate/reactivate/cold-storage
 * lifecycles, and settings-only export stripping of `nodeOnlyPinnedCharacterIds`.
 */
import { describe, test, expect, afterAll } from 'vitest'
import { spawn, type ChildProcess } from 'node:child_process'
import path from 'node:path'
import zlib from 'node:zlib'
import Database from 'better-sqlite3'
import { Packr } from 'msgpackr'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'
import { encodeBackup } from './helpers/encode.js'
import { decodeBackup } from './helpers/decode.js'
import { createSeedBackup } from './helpers/seed.js'
import { decodeRisuDat } from './helpers/normalize.js'

const utils = require('../../server/node/utils.cjs') as typeof import('../../server/node/utils.cjs')

const PROJECT_ROOT = path.resolve(import.meta.dirname, '..', '..')
const SERVER_SCRIPT = path.join(PROJECT_ROOT, 'server', 'node', 'server.cjs')

const MAGIC_RAW = Buffer.from([0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7])
const COLD_STORAGE_HEADER = '\uEF01COLDSTORAGE\uEF01'
const DAY_MS = 24 * 60 * 60 * 1000
const packr = new Packr({ useRecords: false })
const encodeDb = (data: unknown) => Buffer.concat([MAGIC_RAW, packr.encode(data)])
const hex = (s: string) => Buffer.from(s, 'utf-8').toString('hex')
const DB_KEY_HEX = hex('database/database.bin')

const servers: ServerHandle[] = []
afterAll(async () => {
  await Promise.allSettled(servers.map(s => s.cleanup()))
})

async function getFreePort(): Promise<number> {
  const { createServer } = await import('node:net')
  return new Promise((resolve, reject) => {
    const srv = createServer()
    srv.listen(0, () => {
      const addr = srv.address()
      if (addr && typeof addr === 'object') {
        const port = addr.port
        srv.close(() => resolve(port))
      } else {
        srv.close(() => reject(new Error('Unable to determine port')))
      }
    })
    srv.on('error', reject)
  })
}

async function stopProcessOnly(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null) return
  child.kill('SIGTERM')
  await new Promise<void>((resolve) => {
    const t = setTimeout(() => {
      if (child.exitCode === null) child.kill('SIGKILL')
      resolve()
    }, 3000)
    child.once('exit', () => { clearTimeout(t); resolve() })
  })
}

async function startServerInCwd(cwd: string, password: string, env: Record<string, string> = {}): Promise<ServerHandle> {
  const port = await getFreePort()
  const child = spawn(process.execPath, [SERVER_SCRIPT], {
    cwd,
    env: { ...process.env, PORT: String(port), NODE_ENV: 'test', ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let stderrBuf = ''
  child.stderr?.on('data', (chunk: Buffer) => { stderrBuf += chunk.toString() })

  await new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error(`Server restart timeout\nstderr: ${stderrBuf}`)), 10_000)
    child.stdout?.on('data', (chunk: Buffer) => {
      if (chunk.toString().includes('[Server]') && chunk.toString().includes('server is running')) {
        clearTimeout(timeout)
        resolve()
      }
    })
    child.on('error', (err) => { clearTimeout(timeout); reject(err) })
    child.on('exit', (code) => { clearTimeout(timeout); reject(new Error(`Server exited early (${code})\nstderr: ${stderrBuf}`)) })
  })

  const handle: ServerHandle = {
    port,
    password,
    cwd,
    child,
    cleanup: async () => { await stopProcessOnly(child) },
  }
  servers.push(handle)
  return handle
}

function withSqlite<T>(cwd: string, fn: (db: Database.Database) => T): T {
  const db = new Database(path.join(cwd, 'save', 'risuai.db'))
  db.pragma('busy_timeout = 5000')
  try {
    return fn(db)
  } finally {
    db.close()
  }
}

async function readDb(client: RisuClient) {
  const res = await client.fetch('/api/read', { headers: { 'file-path': DB_KEY_HEX } })
  expect(res.status).toBe(200)
  const db = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await res.arrayBuffer()))) as any
  return { db, hash: utils.calculateHash(db).toString(16) }
}

function sendPatch(client: RisuClient, patch: unknown[], expectedHash: string) {
  return client.fetch('/api/patch', {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'file-path': DB_KEY_HEX },
    body: JSON.stringify({ patch, expectedHash }),
  })
}

describe('character manager stats projections', () => {
  test('handles empty DB and rejects invalid view query with 400 + no-store', async () => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const actRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(actRes.status).toBe(200)
    expect(actRes.headers.get('cache-control')).toBe('no-store')
    expect(await actRes.json()).toEqual({ view: 'activity', epoch: expect.any(String), revision: expect.any(Number), characters: [] })

    const sizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(sizeRes.status).toBe(200)
    expect(sizeRes.headers.get('cache-control')).toBe('no-store')
    expect(await sizeRes.json()).toEqual({ view: 'size', estimated: true, epoch: expect.any(String), revision: expect.any(Number), characters: [] })

    const badRes = await client.fetch('/api/db/stats/characters?view=bogus')
    expect(badRes.status).toBe(400)
    expect(badRes.headers.get('cache-control')).toBe('no-store')
    expect(await badRes.json()).toEqual({ error: 'Invalid stats view', code: 'INVALID_STATS_VIEW' })

    const emptyViewRes = await client.fetch('/api/db/stats/characters?view=')
    expect(emptyViewRes.status).toBe(400)
    expect(emptyViewRes.headers.get('cache-control')).toBe('no-store')
    expect(await emptyViewRes.json()).toEqual({ error: 'Invalid stats view', code: 'INVALID_STATS_VIEW' })
  })

  test('preserves exact millisecond recentActivity across pre-open, post-open, restart, deactivate, legacy archive, reactivate, and live chat post', async () => {
    const now = Date.now()
    const sixtyDaysAgo = now - 60 * DAY_MS
    const yesterday = now - 1 * DAY_MS
    const newerMsgTime = now - 60_000

    const CHAR_ACTIVE = 'char-maintainer'
    const CHAR_EMPTY = 'char-no-history'

    const database = {
      characters: [
        {
          chaId: CHAR_ACTIVE,
          type: 'character',
          name: 'Maintainer Case',
          desc: 'Old lastInteraction but recent message',
          firstMessage: 'hello',
          image: '',
          lastInteraction: sixtyDaysAgo,
          chats: [
            {
              id: 'chat-m-0',
              name: 'Main Chat',
              lastDate: sixtyDaysAgo + 5_000,
              localLore: [],
              note: '',
              message: [
                { role: 'user', data: 'old prompt', time: sixtyDaysAgo + 1_000 },
                { role: 'char', data: 'yesterday reply', time: yesterday },
                { role: 'user', data: 'out-of-order older msg', time: sixtyDaysAgo + 2_000 },
              ],
            },
          ],
          chatPage: 0,
        },
        {
          chaId: CHAR_EMPTY,
          type: 'character',
          name: 'Fresh Card',
          desc: 'No history yet',
          firstMessage: 'hi',
          image: '',
          lastInteraction: 0,
          chats: [],
          chatPage: 0,
        },
      ],
      characterOrder: [CHAR_ACTIVE, CHAR_EMPTY],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const seed = encodeBackup([{ name: 'database.risudat', data: encodeDb(database) }])
    const srv = await spawnServer()
    servers.push(srv)
    let client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(seed)).ok).toBe(true)

    const getActivityMap = async (c: RisuClient) => {
      const res = await c.fetch('/api/db/stats/characters?view=activity')
      expect(res.status).toBe(200)
      expect(res.headers.get('cache-control')).toBe('no-store')
      const body = await res.json() as { view: string; characters: Array<any> }
      expect(body.view).toBe('activity')
      return new Map(body.characters.map((row) => [row.chaId, row]))
    }

    // 1. Pre-open stub state (client reads stripped DB, has not opened chat body).
    const initialDb = await readDb(client)
    expect(initialDb.db.characters[0].chats[0]._stub).toBe(true)
    const preOpen = await getActivityMap(client)
    expect(preOpen.get(CHAR_ACTIVE)).toEqual({ chaId: CHAR_ACTIVE, archivedAt: null, recentActivity: yesterday })
    expect(preOpen.get(CHAR_EMPTY)).toEqual({ chaId: CHAR_EMPTY, archivedAt: null, recentActivity: 0 })

    // 2. Post-open hydrated chat (open via /api/chat-content).
    const chatRes = await client.fetch(`/api/chat-content/${CHAR_ACTIVE}/0`, {
      headers: { 'x-chat-id': 'chat-m-0' },
    })
    expect(chatRes.status).toBe(200)
    const postOpen = await getActivityMap(client)
    expect(postOpen.get(CHAR_ACTIVE)).toEqual({ chaId: CHAR_ACTIVE, archivedAt: null, recentActivity: yesterday })

    // 3. Post-flush & server restart.
    await client.exportBackup() // flushes pending persist to disk
    await stopProcessOnly(srv.child)
    const restarted = await startServerInCwd(srv.cwd, srv.password)
    client = await createClient(restarted.port, restarted.password)
    const postRestart = await getActivityMap(client)
    expect(postRestart.get(CHAR_ACTIVE)).toEqual({ chaId: CHAR_ACTIVE, archivedAt: null, recentActivity: yesterday })

    // 4. Post-deactivate (archive + patch): persisted in archive-meta and matches exact ms.
    const archRes = await client.fetch(`/api/characters/${CHAR_ACTIVE}/archive`, { method: 'POST' })
    expect(archRes.status).toBe(200)
    const { stub } = await archRes.json() as { ok: boolean; stub: any }
    const beforePatch = await readDb(client)
    const idx = beforePatch.db.characters.findIndex((c: any) => c.chaId === CHAR_ACTIVE)
    const patched = await sendPatch(client, [
      { op: 'remove', path: `/characters/${idx}` },
      { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [stub] },
    ], beforePatch.hash)
    expect(patched.status).toBe(200)

    const metaKey = `archive-meta/${CHAR_ACTIVE}/${stub.archivedAt}`
    const storedMeta = withSqlite(srv.cwd, (db) => {
      const row = db.prepare('SELECT value FROM kv WHERE key = ?').get(metaKey) as { value: Buffer }
      return JSON.parse(row.value.toString('utf-8'))
    })
    expect(storedMeta.recentActivity).toBe(yesterday)

    const postDeactivate = await getActivityMap(client)
    expect(postDeactivate.get(CHAR_ACTIVE)).toEqual({
      chaId: CHAR_ACTIVE,
      archivedAt: stub.archivedAt,
      recentActivity: yesterday,
    })

    // 5. Legacy archive fallback: strip `recentActivity` from archive-meta in SQLite.
    // GET ?view=activity must compute exact value from archive payload without mutating KV.
    const legacyMeta = { ...storedMeta }
    delete legacyMeta.recentActivity
    withSqlite(srv.cwd, (db) => {
      db.prepare('UPDATE kv SET value = ? WHERE key = ?')
        .run(Buffer.from(JSON.stringify(legacyMeta), 'utf-8'), metaKey)
    })
    const fromLegacy = await getActivityMap(client)
    expect(fromLegacy.get(CHAR_ACTIVE)).toEqual({
      chaId: CHAR_ACTIVE,
      archivedAt: stub.archivedAt,
      recentActivity: yesterday,
    })
    // Verify GET did NOT mutate KV.
    const metaAfterGet = withSqlite(srv.cwd, (db) => {
      const row = db.prepare('SELECT value FROM kv WHERE key = ?').get(metaKey) as { value: Buffer }
      return JSON.parse(row.value.toString('utf-8'))
    })
    expect(metaAfterGet.recentActivity).toBeUndefined()

    // 6. Post-reactivate (activate + patch): still exact millisecond equality.
    const actRes = await client.fetch(`/api/characters/${CHAR_ACTIVE}/activate`, { method: 'POST' })
    expect(actRes.status).toBe(200)
    const { character: restoredChar } = await actRes.json() as { ok: boolean; character: any }
    const beforeRestore = await readDb(client)
    const restoredPatch = await sendPatch(client, [
      { op: 'add', path: '/characters/-', value: restoredChar },
      { op: 'replace', path: '/nodeOnlyArchivedCharacters', value: [] },
    ], beforeRestore.hash)
    expect(restoredPatch.status).toBe(200)

    const postReactivate = await getActivityMap(client)
    expect(postReactivate.get(CHAR_ACTIVE)).toEqual({
      chaId: CHAR_ACTIVE,
      archivedAt: null,
      recentActivity: yesterday,
    })

    // 7. Live POST /api/chat-content with newer message immediately advances recentActivity before flush.
    const liveChatRes = await client.fetch(`/api/chat-content/${CHAR_ACTIVE}/0`, {
      headers: { 'x-chat-id': restoredChar.chats[0].id },
    })
    const liveChat = await utils.decodeRisuSave(Buffer.from(await liveChatRes.arrayBuffer())) as any
    liveChat.message.push({ role: 'user', data: 'brand new message', time: newerMsgTime })
    const saveRes = await client.fetch(`/api/chat-content/${CHAR_ACTIVE}/0`, {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'x-chat-id': restoredChar.chats[0].id },
      body: new Uint8Array(encodeDb(liveChat)),
    })
    expect(saveRes.status).toBe(200)

    const postLiveMsg = await getActivityMap(client)
    expect(postLiveMsg.get(CHAR_ACTIVE)).toEqual({
      chaId: CHAR_ACTIVE,
      archivedAt: null,
      recentActivity: newerMsgTime,
    })
  })

  test('cold-storage chat activity is read-only and restoreColdStorageChat does not fabricate Date.now()', async () => {
    const now = Date.now()
    const historicalLastDate = now - 90 * DAY_MS
    const historicalMsgTime = now - 45 * DAY_MS
    const COLD_KEY_WITH_DATE = 'aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee'
    const COLD_KEY_NO_DATE = '11111111-2222-4333-8444-555555555555'

    const database = {
      characters: [
        {
          chaId: 'cold-chat-char',
          type: 'character',
          name: 'Cold Chat Character',
          desc: 'Has cold-storage sentinel chats',
          firstMessage: 'hi',
          image: '',
          lastInteraction: now - 100 * DAY_MS,
          chats: [
            {
              id: 'cold-chat-0',
              name: 'Cold With Date',
              lastDate: historicalLastDate,
              localLore: [],
              note: '',
              message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${COLD_KEY_WITH_DATE}`, time: now }],
            },
            {
              id: 'cold-chat-1',
              name: 'Cold Without Date',
              localLore: [],
              note: '',
              message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${COLD_KEY_NO_DATE}` }],
            },
          ],
          chatPage: 0,
        },
      ],
      characterOrder: ['cold-chat-char'],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // Write database.bin and legacy plain-JSON coldstorage/.json entries directly so
    // we can also verify GET ?view=activity does not migrate legacy cold keys.
    const coldPayload0 = {
      message: [
        { role: 'user', data: 'from long ago', time: historicalMsgTime },
      ],
    }
    const coldPayload1 = [
      { role: 'user', data: 'even older', time: now - 70 * DAY_MS },
    ]
    const writeRaw = (key: string, buf: Buffer) => client.fetch('/api/write', {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'file-path': hex(key) },
      body: new Uint8Array(buf),
    })

    expect((await writeRaw(`coldstorage/${COLD_KEY_WITH_DATE}.json`, Buffer.from(JSON.stringify(coldPayload0), 'utf-8'))).status).toBe(200)
    expect((await writeRaw(`coldstorage/${COLD_KEY_NO_DATE}`, zlib.gzipSync(Buffer.from(JSON.stringify(coldPayload1), 'utf-8')))).status).toBe(200)
    expect((await writeRaw('database/database.bin', encodeDb(database))).status).toBe(200)

    // Pre-open ?view=activity: reads cold entries read-only, ignores sentinel `time: now`.
    const preRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(preRes.status).toBe(200)
    const preBody = await preRes.json() as { view: string; characters: Array<any> }
    expect(preBody.characters).toEqual([
      { chaId: 'cold-chat-char', archivedAt: null, recentActivity: historicalMsgTime },
    ])

    // Legacy `.json` key must still exist untouched (read-only GET, migrateLegacy: false).
    const legacyStillExists = withSqlite(srv.cwd, (db) =>
      Boolean(db.prepare('SELECT 1 FROM kv WHERE key = ?').get(`coldstorage/${COLD_KEY_WITH_DATE}.json`)),
    )
    expect(legacyStillExists).toBe(true)

    // Open both cold chats via /api/chat-content to trigger restoreColdStorageChat.
    const open0 = await client.fetch('/api/chat-content/cold-chat-char/0', {
      headers: { 'x-chat-id': 'cold-chat-0' },
    })
    expect(open0.status).toBe(200)
    const restored0 = await utils.decodeRisuSave(Buffer.from(await open0.arrayBuffer())) as any
    expect(restored0.message).toEqual(coldPayload0.message)
    // Restores max(finite chat.lastDate, all finite msg.time): 45d > 90d list date.
    expect(restored0.lastDate).toBe(historicalMsgTime)

    const open1 = await client.fetch('/api/chat-content/cold-chat-char/1', {
      headers: { 'x-chat-id': 'cold-chat-1' },
    })
    expect(open1.status).toBe(200)
    const restored1 = await utils.decodeRisuSave(Buffer.from(await open1.arrayBuffer())) as any
    expect(restored1.message).toEqual(coldPayload1)
    // No list date, so message timestamp populates lastDate without fabricating Date.now().
    expect(restored1.lastDate).toBe(now - 70 * DAY_MS)

    // Post-restore ?view=activity must match pre-open down to the millisecond.
    const postRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(postRes.status).toBe(200)
    const postBody = await postRes.json() as { view: string; characters: Array<any> }
    expect(postBody.characters).toEqual([
      { chaId: 'cold-chat-char', archivedAt: null, recentActivity: historicalMsgTime },
    ])
  })

  test('?view=size includes stripped additionalAssetManifest assets, verifies archive integrity, and keeps default endpoint unchanged', async () => {
    const ADD_ASSET_BYTES = Buffer.alloc(12_345, 0x41)
    const ARCH_ASSET_BYTES = Buffer.alloc(7_777, 0x42)
    const SHARED_ASSET_BYTES = Buffer.alloc(3_333, 0x43)
    const ORPHAN_ASSET_BYTES = Buffer.alloc(9_999, 0x44)

    const database = {
      characters: [
        {
          chaId: 'char-manifest',
          type: 'character',
          name: 'Manifest Owner',
          desc: 'Has stripped additionalAssetManifest',
          firstMessage: 'hi',
          image: 'assets/shared.png',
          additionalAssets: [['bg-big', 'assets/manifest-big.png', 'png']],
          chats: [{ id: 'cm-0', name: 'Chat', localLore: [], note: '', message: [{ role: 'user', data: 'hello' }] }],
          chatPage: 0,
        },
        {
          chaId: 'char-archived',
          type: 'character',
          name: 'Archived Target',
          desc: 'Will be deactivated',
          firstMessage: 'bye',
          image: 'assets/shared.png',
          additionalAssets: [['arch-bg', 'assets/arch-big.png', 'png']],
          chats: [{ id: 'ca-0', name: 'Chat', localLore: [], note: '', message: [{ role: 'user', data: 'archived hello' }] }],
          chatPage: 0,
        },
      ],
      characterOrder: ['char-manifest', 'char-archived'],
      nodeOnlyPinnedCharacterIds: ['char-manifest', 'char-archived'],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const seed = encodeBackup([
      { name: 'database.risudat', data: encodeDb(database) },
      { name: 'manifest-big.png', data: ADD_ASSET_BYTES },
      { name: 'arch-big.png', data: ARCH_ASSET_BYTES },
      { name: 'shared.png', data: SHARED_ASSET_BYTES },
      { name: 'orphan-unused.png', data: ORPHAN_ASSET_BYTES },
    ])

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(seed)).ok).toBe(true)

    // Warm dbCache via /api/read and verify additionalAssets was stripped to additionalAssetManifest.
    const loaded = await readDb(client)
    const manifestChar = loaded.db.characters.find((c: any) => c.chaId === 'char-manifest')
    const activeArchChar = loaded.db.characters.find((c: any) => c.chaId === 'char-archived')
    expect(manifestChar.additionalAssets).toBeUndefined()
    expect(manifestChar.additionalAssetManifest?.id).toBeTruthy()
    expect(activeArchChar.additionalAssets).toBeUndefined()
    expect(activeArchChar.additionalAssetManifest?.id).toBeTruthy()

    // Capture active ?view=size BEFORE archiving char-archived (stripped manifest state) to assert
    // exact byte-for-byte equality with hydrated archived state below.
    const preArchiveSizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(preArchiveSizeRes.status).toBe(200)
    const preArchiveSizeBody = await preArchiveSizeRes.json() as any
    const activeArchBytesBeforeDeactivate = preArchiveSizeBody.characters.find((c: any) => c.chaId === 'char-archived').totalBytes as number
    expect(activeArchBytesBeforeDeactivate).toBeGreaterThan(ARCH_ASSET_BYTES.length)

    // Deactivate char-archived.
    const archRes = await client.fetch('/api/characters/char-archived/archive', { method: 'POST' })
    expect(archRes.status).toBe(200)
    const { stub } = await archRes.json() as { ok: boolean; stub: any }
    const idx = loaded.db.characters.findIndex((c: any) => c.chaId === 'char-archived')
    expect((await sendPatch(client, [
      { op: 'remove', path: `/characters/${idx}` },
      { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [stub] },
    ], loaded.hash)).status).toBe(200)

    // Flush pending persist so default GET /api/db/stats/characters (which reads
    // database.bin from disk) observes the same deactivated state as warm dbCache.
    await client.exportBackup()

    // Verify default GET /api/db/stats/characters (no view) keeps backward-compatible shape.
    const defaultRes = await client.fetch('/api/db/stats/characters')
    expect(defaultRes.status).toBe(200)
    const defaultBody = await defaultRes.json() as any
    expect(defaultBody.view).toBeUndefined()
    expect(defaultBody.chatBytesNote).toBeTypeOf('string')
    expect(defaultBody.orphan).toMatchObject({ available: true, count: 1, totalSize: ORPHAN_ASSET_BYTES.length })
    const defaultArchived = defaultBody.characters.find((c: any) => c.chaId === 'char-archived')
    expect(defaultArchived.archived).toBe(true)

    // Verify ?view=size returns estimated view without orphan block, includes stripped
    // additionalAssetManifest asset bytes, and attributes shared.png only to first owner.
    const sizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(sizeRes.status).toBe(200)
    expect(sizeRes.headers.get('cache-control')).toBe('no-store')
    const sizeBody = await sizeRes.json() as any
    expect(sizeBody.view).toBe('size')
    expect(sizeBody.estimated).toBe(true)
    expect(sizeBody.orphan).toBeUndefined()

    const manifestRow = sizeBody.characters.find((c: any) => c.chaId === 'char-manifest')
    const archivedRow = sizeBody.characters.find((c: any) => c.chaId === 'char-archived')
    expect(manifestRow.archivedAt).toBeNull()
    expect(manifestRow.totalBytes).toBeGreaterThanOrEqual(ADD_ASSET_BYTES.length + SHARED_ASSET_BYTES.length)
    // Active manifest-backed card and hydrated archived card must produce the EXACT same byte count.
    expect(archivedRow.totalBytes).toBe(activeArchBytesBeforeDeactivate)
    expect(archivedRow).toEqual({
      chaId: 'char-archived',
      archivedAt: stub.archivedAt,
      totalBytes: defaultArchived.totalBytes,
    })

    // Settings-only export must clear nodeOnlyPinnedCharacterIds.
    const settingsRes = await client.fetch('/api/backup/export?mode=settings')
    expect(settingsRes.status).toBe(200)
    const settingsEntries = decodeBackup(Buffer.from(await settingsRes.arrayBuffer()))
    const settingsDb = decodeRisuDat(settingsEntries.find((e) => e.name === 'database.risudat')!.data) as any
    expect(settingsDb.nodeOnlyPinnedCharacterIds).toEqual([])

    // Corrupt archive payload bytes (keep non-empty row) -> BOTH ?view=activity and
    // ?view=size must fail closed with ARCHIVE_UNAVAILABLE (matching /activate HTTP 400).
    const archivePayloadKey = `archive/char-archived/${stub.archivedAt}`
    withSqlite(srv.cwd, (db) => {
      db.prepare('UPDATE kv SET value = ? WHERE key = ?')
        .run(Buffer.from('not-a-valid-risusave-payload'), archivePayloadKey)
    })
    const sizeCorruptRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(sizeCorruptRes.status).toBe(200)
    const sizeCorruptBody = await sizeCorruptRes.json() as any
    expect(sizeCorruptBody.characters.find((c: any) => c.chaId === 'char-archived')).toEqual({
      chaId: 'char-archived',
      archivedAt: stub.archivedAt,
      totalBytes: null,
      unavailable: 'ARCHIVE_UNAVAILABLE',
    })
    const actCorruptRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(actCorruptRes.status).toBe(200)
    const actCorruptBody = await actCorruptRes.json() as any
    expect(actCorruptBody.characters.find((c: any) => c.chaId === 'char-archived')).toEqual({
      chaId: 'char-archived',
      archivedAt: stub.archivedAt,
      recentActivity: null,
      unavailable: 'ARCHIVE_UNAVAILABLE',
    })

    // Delete archive payload row -> ?view=size must fail closed with ARCHIVE_UNAVAILABLE.
    withSqlite(srv.cwd, (db) => {
      db.prepare('DELETE FROM kv WHERE key = ?').run(archivePayloadKey)
    })
    const sizeMissingArch = await (await client.fetch('/api/db/stats/characters?view=size')).json() as any
    expect(sizeMissingArch.characters.find((c: any) => c.chaId === 'char-archived')).toEqual({
      chaId: 'char-archived',
      archivedAt: stub.archivedAt,
      totalBytes: null,
      unavailable: 'ARCHIVE_UNAVAILABLE',
    })

    // Corrupt SQLite asset_manifests row -> ?view=size must fail closed with ASSET_MANIFEST_UNAVAILABLE.
    withSqlite(srv.cwd, (db) => {
      db.prepare('DELETE FROM asset_manifest_live').run()
      db.prepare('DELETE FROM asset_manifests').run()
    })
    const sizeMissingManifest = await (await client.fetch('/api/db/stats/characters?view=size')).json() as any
    expect(sizeMissingManifest.characters.find((c: any) => c.chaId === 'char-manifest')).toEqual({
      chaId: 'char-manifest',
      archivedAt: null,
      totalBytes: null,
      unavailable: 'ASSET_MANIFEST_UNAVAILABLE',
    })
  })

  test('cold-cache ?view=activity and ?view=size reflect POSTed chat overlay with zero KV writes', async () => {
    const now = Date.now()
    const initialTime = now - 30 * DAY_MS
    const postedTime = now - 5_000
    const CHAR_ID = 'cold-overlay-char'
    const CHAT_ID = 'cold-overlay-chat-0'

    const database = {
      characters: [
        {
          chaId: CHAR_ID,
          type: 'character',
          name: 'Cold Overlay Char',
          desc: 'Test cold-path read-only projection',
          firstMessage: 'hi',
          image: '',
          lastInteraction: initialTime,
          chats: [
            {
              id: CHAT_ID,
              name: 'Chat 0',
              lastDate: initialTime,
              localLore: [],
              note: '',
              message: [{ role: 'user', data: 'initial', time: initialTime }],
            },
          ],
          chatPage: 0,
        },
      ],
      characterOrder: [CHAR_ID],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const seed = encodeBackup([{ name: 'database.risudat', data: encodeDb(database) }])
    const srv = await spawnServer()
    servers.push(srv)
    let client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(seed)).ok).toBe(true)
    await client.exportBackup()

    // Restart so dbCache is completely cold (do NOT call /api/read before stats).
    await stopProcessOnly(srv.child)
    const restarted = await startServerInCwd(srv.cwd, srv.password)
    client = await createClient(restarted.port, restarted.password)

    // Snapshot kv before POST + cold stats.
    const beforePost = withSqlite(srv.cwd, (db) => {
      const row = db.prepare('SELECT value, updated_at FROM kv WHERE key = ?').get('database/database.bin') as { value: Buffer; updated_at: number }
      return { updatedAt: row.updated_at, value: Buffer.from(row.value) }
    })

    // POST a much larger, newer chat body while dbCache is still cold (schedules debounced save timer).
    // Intentionally set posted `lastDate` (postedTime) higher than the newest message time
    // (postedTime - 1) so cold projection and warm projection after `/api/read` are verified
    // to both respect the authoritative persisted `lastDate` (`initialTime`) and return the
    // exact same canonical timestamp (`postedTime - 1`).
    const bigPayload = 'X'.repeat(8192)
    const msgTime = postedTime - 1
    const updatedChat = {
      id: CHAT_ID,
      name: 'Chat 0',
      lastDate: postedTime,
      localLore: [],
      note: '',
      message: [
        { role: 'user', data: 'initial', time: initialTime },
        { role: 'char', data: bigPayload, time: msgTime },
      ],
    }
    const postRes = await client.fetch(`/api/chat-content/${CHAR_ID}/0`, {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'x-chat-id': CHAT_ID },
      body: new Uint8Array(encodeDb(updatedChat)),
    })
    expect(postRes.status).toBe(200)

    // Snapshot kv right after POST (debounced save timer has NOT flushed yet).
    const afterPost = withSqlite(srv.cwd, (db) => {
      const row = db.prepare('SELECT value, updated_at FROM kv WHERE key = ?').get('database/database.bin') as { value: Buffer; updated_at: number }
      return { updatedAt: row.updated_at, value: Buffer.from(row.value) }
    })
    expect(afterPost.updatedAt).toBe(beforePost.updatedAt)
    expect(afterPost.value.equals(beforePost.value)).toBe(true)

    // Cold GET ?view=activity and ?view=size must reflect the POSTed chat overlay...
    const actRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(actRes.status).toBe(200)
    expect(await actRes.json()).toEqual({
      view: 'activity',
      epoch: expect.any(String),
      revision: expect.any(Number),
      characters: [{ chaId: CHAR_ID, archivedAt: null, recentActivity: msgTime }],
    })

    const sizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(sizeRes.status).toBe(200)
    const sizeBody = await sizeRes.json() as { view: string; estimated: boolean; epoch: string; revision: number; characters: Array<any> }
    expect(sizeBody.characters).toHaveLength(1)
    expect(sizeBody.characters[0].chaId).toBe(CHAR_ID)
    expect(sizeBody.characters[0].totalBytes).toBeGreaterThanOrEqual(bigPayload.length)

    // ...and must perform ZERO KV writes (database.bin blob & updated_at unchanged, pending timer not flushed).
    const afterStats = withSqlite(srv.cwd, (db) => {
      const row = db.prepare('SELECT value, updated_at FROM kv WHERE key = ?').get('database/database.bin') as { value: Buffer; updated_at: number }
      return { updatedAt: row.updated_at, value: Buffer.from(row.value) }
    })
    expect(afterStats.updatedAt).toBe(afterPost.updatedAt)
    expect(afterStats.value.equals(afterPost.value)).toBe(true)

    // Warm the stripped DB cache via /api/read and prove warm projection returns
    // the exact same millisecond timestamp as the cold projection.
    const readRes = await client.fetch('/api/read', {
      headers: { 'file-path': Buffer.from('database/database.bin', 'utf-8').toString('hex') },
    })
    expect(readRes.status).toBe(200)
    const warmActRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(warmActRes.status).toBe(200)
    expect(await warmActRes.json()).toEqual({
      view: 'activity',
      epoch: expect.any(String),
      revision: expect.any(Number),
      characters: [{ chaId: CHAR_ID, archivedAt: null, recentActivity: msgTime }],
    })
  })

  test('archived character with cold-storage chat evaluates live and matches post-reactivation after /api/remove deletes cold storage', async () => {
    const now = Date.now()
    const historicalMsgTime = now - 25 * DAY_MS
    const CHAR_ID = 'arch-cold-char'
    const COLD_KEY = '22222222-3333-4444-8555-666666666666'

    const database = {
      characters: [
        {
          chaId: CHAR_ID,
          type: 'character',
          name: 'Archived Cold Char',
          desc: 'Deactivated while referencing cold storage',
          firstMessage: 'hi',
          image: '',
          lastInteraction: now - 80 * DAY_MS,
          chats: [
            {
              id: 'arch-cold-chat-0',
              name: 'Cold Chat',
              lastDate: now - 60 * DAY_MS,
              localLore: [],
              note: '',
              message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${COLD_KEY}` }],
            },
          ],
          chatPage: 0,
        },
      ],
      characterOrder: [CHAR_ID],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    const writeRaw = (key: string, buf: Buffer) => client.fetch('/api/write', {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'file-path': hex(key) },
      body: new Uint8Array(buf),
    })

    const coldPayload = { message: [{ role: 'user', data: 'cold history', time: historicalMsgTime }] }
    expect((await writeRaw(`coldstorage/${COLD_KEY}`, zlib.gzipSync(Buffer.from(JSON.stringify(coldPayload), 'utf-8')))).status).toBe(200)
    expect((await writeRaw('database/database.bin', encodeDb(database))).status).toBe(200)

    // Deactivate character (archive + patch).
    const archRes = await client.fetch(`/api/characters/${CHAR_ID}/archive`, { method: 'POST' })
    expect(archRes.status).toBe(200)
    const { stub } = await archRes.json() as { ok: boolean; stub: any }
    const beforePatch = await readDb(client)
    expect((await sendPatch(client, [
      { op: 'remove', path: '/characters/0' },
      { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [stub] },
    ], beforePatch.hash)).status).toBe(200)

    // Verify archive-meta records coldStorageKeys and omits persisted recentActivity.
    const metaKey = `archive-meta/${CHAR_ID}/${stub.archivedAt}`
    const storedMeta = withSqlite(srv.cwd, (db) => {
      const row = db.prepare('SELECT value FROM kv WHERE key = ?').get(metaKey) as { value: Buffer }
      return JSON.parse(row.value.toString('utf-8'))
    })
    expect(storedMeta.coldStorageKeys).toEqual([COLD_KEY])
    expect(storedMeta.recentActivity).toBeUndefined()

    // While cold-storage entry exists, archived ?view=activity returns exact historical timestamp.
    const liveRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(liveRes.status).toBe(200)
    expect(await liveRes.json()).toEqual({
      view: 'activity',
      epoch: expect.any(String),
      revision: expect.any(Number),
      characters: [{ chaId: CHAR_ID, archivedAt: stub.archivedAt, recentActivity: historicalMsgTime }],
    })

    // Delete cold-storage entry via /api/remove -> archived ?view=activity must immediately fail closed.
    const delRes = await client.fetch('/api/remove', {
      headers: { 'file-path': hex(`coldstorage/${COLD_KEY}`) },
    })
    expect(delRes.status).toBe(200)

    const afterRemoveArchived = await client.fetch('/api/db/stats/characters?view=activity')
    expect(afterRemoveArchived.status).toBe(200)
    expect(await afterRemoveArchived.json()).toEqual({
      view: 'activity',
      epoch: expect.any(String),
      revision: expect.any(Number),
      characters: [{
        chaId: CHAR_ID,
        archivedAt: stub.archivedAt,
        recentActivity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      }],
    })

    // Reactivate character (activate + patch) -> active ?view=activity must match identically.
    const actRes = await client.fetch(`/api/characters/${CHAR_ID}/activate`, { method: 'POST' })
    expect(actRes.status).toBe(200)
    const { character: restoredChar } = await actRes.json() as { ok: boolean; character: any }
    const beforeRestore = await readDb(client)
    expect((await sendPatch(client, [
      { op: 'add', path: '/characters/-', value: restoredChar },
      { op: 'replace', path: '/nodeOnlyArchivedCharacters', value: [] },
    ], beforeRestore.hash)).status).toBe(200)

    const afterReactivate = await client.fetch('/api/db/stats/characters?view=activity')
    expect(afterReactivate.status).toBe(200)
    expect(await afterReactivate.json()).toEqual({
      view: 'activity',
      epoch: expect.any(String),
      revision: expect.any(Number),
      characters: [{
        chaId: CHAR_ID,
        archivedAt: null,
        recentActivity: null,
        unavailable: 'COLD_STORAGE_UNAVAILABLE',
      }],
    })
  })

  test('?view=size reserves first owner shared asset bytes in DB order even when first owner fails with CHAT_MISSING', async () => {
    const SHARED_IMG = Buffer.alloc(24_000, 0x55)
    const database = {
      characters: [
        {
          chaId: 'owner-a-broken-chat',
          type: 'character',
          name: 'Owner A',
          desc: 'First owner with missing/null chat slot',
          firstMessage: 'hi',
          image: 'assets/shared-b5.png',
          chats: [null],
          chatPage: 0,
        },
        {
          chaId: 'owner-b-valid',
          type: 'character',
          name: 'Owner B',
          desc: 'Second owner sharing the same image',
          firstMessage: 'hi',
          image: 'assets/shared-b5.png',
          chats: [{ id: 'b-chat-0', name: 'Chat', localLore: [], note: '', message: [{ role: 'user', data: 'ok' }] }],
          chatPage: 0,
        },
      ],
      characterOrder: ['owner-a-broken-chat', 'owner-b-valid'],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const seed = encodeBackup([
      { name: 'database.risudat', data: encodeDb(database) },
      { name: 'shared-b5.png', data: SHARED_IMG },
    ])

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(seed)).ok).toBe(true)

    const sizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(sizeRes.status).toBe(200)
    const sizeBody = await sizeRes.json() as { view: string; estimated: boolean; characters: Array<any> }
    const rowA = sizeBody.characters.find((c) => c.chaId === 'owner-a-broken-chat')
    const rowB = sizeBody.characters.find((c) => c.chaId === 'owner-b-valid')

    expect(rowA).toEqual({
      chaId: 'owner-a-broken-chat',
      archivedAt: null,
      totalBytes: null,
      unavailable: 'CHAT_MISSING',
    })
    expect(rowB.archivedAt).toBeNull()
    expect(typeof rowB.totalBytes).toBe('number')
    // Owner B must NOT absorb Owner A's 24 KB shared image bytes.
    expect(rowB.totalBytes).toBeLessThan(SHARED_IMG.length)
  })

  test('POST /api/chat-content and character patches monotonically bump x-character-stats-revision matching ?view=activity & ?view=size', async () => {
    const now = Date.now()
    const sixtyFiveDaysAgo = now - 65 * DAY_MS
    const CHAR_ID = 'rev-track-char'
    const CHAT_ID = 'rev-track-chat-0'

    const database = {
      characters: [
        {
          chaId: CHAR_ID,
          type: 'character',
          name: 'Revision Tracker',
          desc: 'Verifies monotonic stats revision',
          firstMessage: 'hi',
          image: '',
          lastInteraction: sixtyFiveDaysAgo,
          chats: [
            {
              id: CHAT_ID,
              name: 'Chat 0',
              lastDate: sixtyFiveDaysAgo,
              localLore: [],
              note: '',
              message: [{ role: 'user', data: 'old', time: sixtyFiveDaysAgo }],
            },
          ],
          chatPage: 0,
        },
      ],
      characterOrder: [CHAR_ID],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const seed = encodeBackup([{ name: 'database.risudat', data: encodeDb(database) }])
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(seed)).ok).toBe(true)

    const act1Res = await client.fetch('/api/db/stats/characters?view=activity')
    expect(act1Res.status).toBe(200)
    const act1Body = await act1Res.json() as any
    const rev1 = Number(act1Res.headers.get('x-character-stats-revision'))
    const epoch1 = act1Res.headers.get('x-character-stats-epoch')
    expect(rev1).toBeGreaterThan(0)
    expect(epoch1).toBeTruthy()
    expect(act1Body.revision).toBe(rev1)
    expect(act1Body.epoch).toBe(epoch1)

    const chatPostRes = await client.fetch(`/api/chat-content/${CHAR_ID}/0`, {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'x-chat-id': CHAT_ID },
      body: new Uint8Array(encodeDb({
        id: CHAT_ID,
        name: 'Chat 0',
        lastDate: now,
        localLore: [],
        note: '',
        message: [
          { role: 'user', data: 'old', time: sixtyFiveDaysAgo },
          { role: 'user', data: 'today', time: now },
        ],
      })),
    })
    expect(chatPostRes.status).toBe(200)
    const revAfterPost = Number(chatPostRes.headers.get('x-character-stats-revision'))
    expect(revAfterPost).toBeGreaterThan(rev1)
    expect(chatPostRes.headers.get('x-character-stats-epoch')).toBe(epoch1)

    const act2Res = await client.fetch('/api/db/stats/characters?view=activity')
    const act2Body = await act2Res.json() as any
    expect(Number(act2Res.headers.get('x-character-stats-revision'))).toBe(revAfterPost)
    expect(act2Res.headers.get('x-character-stats-epoch')).toBe(epoch1)
    expect(act2Body.revision).toBe(revAfterPost)
    expect(act2Body.epoch).toBe(epoch1)
    expect(act2Body.characters[0].recentActivity).toBe(now)

    const sizeRes = await client.fetch('/api/db/stats/characters?view=size')
    const sizeBody = await sizeRes.json() as any
    expect(Number(sizeRes.headers.get('x-character-stats-revision'))).toBe(revAfterPost)
    expect(sizeRes.headers.get('x-character-stats-epoch')).toBe(epoch1)
    expect(sizeBody.revision).toBe(revAfterPost)
    expect(sizeBody.epoch).toBe(epoch1)

    // Restart server: boot epoch MUST change so open tabs never get trapped behind the previous process counter.
    await client.exportBackup()
    await stopProcessOnly(srv.child)
    const restarted = await startServerInCwd(srv.cwd, srv.password)
    const client2 = await createClient(restarted.port, restarted.password)
    const afterRestartRes = await client2.fetch('/api/db/stats/characters?view=activity')
    expect(afterRestartRes.status).toBe(200)
    const afterRestartBody = await afterRestartRes.json() as any
    const epoch2 = afterRestartRes.headers.get('x-character-stats-epoch')
    expect(epoch2).toBeTruthy()
    expect(epoch2).not.toBe(epoch1)
    expect(afterRestartBody.epoch).toBe(epoch2)
    expect(afterRestartBody.revision).toBe(1)
    expect(Number(afterRestartRes.headers.get('x-character-stats-revision'))).toBe(1)
  })

  test('?view=size uses unified UTF-8 JSON bytes across active, archived, and cold-storage chats (and fails closed when cold storage is deleted)', async () => {
    const now = Date.now()
    const COLD_KEY = '33333333-4444-4555-8666-777777777777'
    const koreanBody = '가'.repeat(88_000) // 264,000 UTF-8 bytes
    const englishBody = 'a'.repeat(240_000) // 240,000 UTF-8 bytes
    const coldPayload = {
      message: [
        { role: 'user', data: '콜드 스토리지 한글 메시지 '.repeat(2_000), time: now - 10 * DAY_MS },
        { role: 'char', data: 'Cold storage reply text '.repeat(2_000), time: now - 9 * DAY_MS },
      ],
      hypaV3Data: { summaries: [{ text: '요약 데이터', chatMemos: ['m1'] }] },
    }

    const database = {
      characters: [
        {
          chaId: 'char-ko-utf8',
          type: 'character',
          name: 'Korean UTF-8',
          desc: 'same-desc',
          firstMessage: 'hi',
          image: '',
          chats: [{ id: 'chat-ko', name: 'Chat', localLore: [], note: '', message: [{ role: 'user', data: koreanBody, time: now }] }],
          chatPage: 0,
        },
        {
          chaId: 'char-en-utf8',
          type: 'character',
          name: 'English UTF-8',
          desc: 'same-desc',
          firstMessage: 'hi',
          image: '',
          chats: [{ id: 'chat-en', name: 'Chat', localLore: [], note: '', message: [{ role: 'user', data: englishBody, time: now }] }],
          chatPage: 0,
        },
        {
          chaId: 'char-cold-size',
          type: 'character',
          name: 'Cold Size Char',
          desc: 'same-desc',
          firstMessage: 'hi',
          image: '',
          chats: [{
            id: 'chat-cold-size',
            name: 'Cold Chat',
            lastDate: now - 20 * DAY_MS,
            localLore: [],
            note: '',
            message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${COLD_KEY}` }],
          }],
          chatPage: 0,
        },
      ],
      characterOrder: ['char-ko-utf8', 'char-en-utf8', 'char-cold-size'],
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    const writeRaw = (key: string, buf: Buffer) => client.fetch('/api/write', {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'file-path': hex(key) },
      body: new Uint8Array(buf),
    })

    expect((await writeRaw(`coldstorage/${COLD_KEY}`, zlib.gzipSync(Buffer.from(JSON.stringify(coldPayload), 'utf-8')))).status).toBe(200)
    expect((await writeRaw('database/database.bin', encodeDb(database))).status).toBe(200)

    const getSizeMap = async () => {
      const res = await client.fetch('/api/db/stats/characters?view=size')
      expect(res.status).toBe(200)
      const body = await res.json() as { characters: Array<any> }
      return new Map(body.characters.map((row) => [row.chaId, row]))
    }

    // 1. Active state: Korean (264k UTF-8 B) MUST strictly exceed English (240k UTF-8 B).
    const activeSizes = await getSizeMap()
    const koActive = activeSizes.get('char-ko-utf8')!.totalBytes as number
    const enActive = activeSizes.get('char-en-utf8')!.totalBytes as number
    const coldBeforeOpen = activeSizes.get('char-cold-size')!.totalBytes as number
    expect(koActive).toBeGreaterThan(264_000)
    expect(enActive).toBeGreaterThan(240_000)
    expect(koActive).toBeGreaterThan(enActive)
    expect(coldBeforeOpen).toBeGreaterThan(100_000)

    // 2. Archive Korean, English, and Cold characters while cold-storage chat is still cold.
    const archKo = await (await client.fetch('/api/characters/char-ko-utf8/archive', { method: 'POST' })).json() as any
    const archEn = await (await client.fetch('/api/characters/char-en-utf8/archive', { method: 'POST' })).json() as any
    const archCold = await (await client.fetch('/api/characters/char-cold-size/archive', { method: 'POST' })).json() as any
    expect(archKo.ok && archEn.ok && archCold.ok).toBe(true)

    const beforeArchPatch = await readDb(client)
    expect((await sendPatch(client, [
      { op: 'replace', path: '/characters', value: [] },
      { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [archKo.stub, archEn.stub, archCold.stub] },
    ], beforeArchPatch.hash)).status).toBe(200)

    // Archived state: Korean > English AND exact byte equality with active state (including cold-storage)!
    const archivedSizes = await getSizeMap()
    expect(archivedSizes.get('char-ko-utf8')!.totalBytes).toBe(koActive)
    expect(archivedSizes.get('char-en-utf8')!.totalBytes).toBe(enActive)
    expect(archivedSizes.get('char-ko-utf8')!.totalBytes).toBeGreaterThan(archivedSizes.get('char-en-utf8')!.totalBytes)
    expect(archivedSizes.get('char-cold-size')!.totalBytes).toBe(coldBeforeOpen)

    // 3. Reactivate cold character and open it via GET /api/chat-content (restores cold chat in memory).
    const reactCold = await (await client.fetch('/api/characters/char-cold-size/activate', { method: 'POST' })).json() as any
    expect(reactCold.ok).toBe(true)
    const beforeReactPatch = await readDb(client)
    expect((await sendPatch(client, [
      { op: 'add', path: '/characters/-', value: reactCold.character },
      { op: 'remove', path: '/nodeOnlyArchivedCharacters/2' },
    ], beforeReactPatch.hash)).status).toBe(200)

    const openColdRes = await client.fetch('/api/chat-content/char-cold-size/0', {
      headers: { 'x-chat-id': reactCold.character.chats[0].id },
    })
    expect(openColdRes.status).toBe(200)

    // Post-open restored size MUST equal pre-open cold size and archived size byte-for-byte!
    const postOpenSizes = await getSizeMap()
    expect(postOpenSizes.get('char-cold-size')!.totalBytes).toBe(coldBeforeOpen)

    // 4. Delete cold-storage entry for an unopened cold character -> ?view=size fails closed as COLD_STORAGE_UNAVAILABLE.
    const COLD_KEY_2 = '44444444-5555-4666-8777-888888888888'
    const dbMissingCold = {
      ...database,
      characters: [
        {
          chaId: 'char-cold-deleted',
          type: 'character',
          name: 'Deleted Cold',
          desc: 'cold deleted',
          firstMessage: 'hi',
          image: '',
          chats: [{
            id: 'chat-cold-del',
            name: 'Cold Deleted',
            localLore: [],
            note: '',
            message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${COLD_KEY_2}` }],
          }],
          chatPage: 0,
        },
      ],
      characterOrder: ['char-cold-deleted'],
    }
    expect((await writeRaw(`coldstorage/${COLD_KEY_2}`, zlib.gzipSync(Buffer.from(JSON.stringify(coldPayload), 'utf-8')))).status).toBe(200)
    expect((await writeRaw('database/database.bin', encodeDb(dbMissingCold))).status).toBe(200)
    expect((await client.fetch('/api/remove', { headers: { 'file-path': hex(`coldstorage/${COLD_KEY_2}`) } })).status).toBe(200)

    const afterDelSizes = await getSizeMap()
    expect(afterDelSizes.get('char-cold-deleted')).toEqual({
      chaId: 'char-cold-deleted',
      archivedAt: null,
      totalBytes: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })
  })

  test('corrupted, chunk-missing, or metadata-mismatched archives fail closed as ARCHIVE_UNAVAILABLE in both ?view=activity and ?view=size, while preserving #132 inlayRefsVersion semantics', async () => {
    const now = Date.now()
    const ninetyDaysAgo = now - 90 * DAY_MS
    const MISSING_COLD_KEY = '55555555-6666-4777-8888-999999999999'
    const CHUNK_MARKER = Buffer.from('\x00RISUCHUNKED\x00', 'binary')

    const makeChar = (chaId: string, chats: any[]) => ({
      chaId,
      type: 'character',
      name: chaId,
      desc: 'archive integrity test',
      firstMessage: 'hi',
      image: '',
      lastInteraction: ninetyDaysAgo,
      chats,
      chatPage: 0,
    })

    const archIds = [
      'arch-healthy',
      'arch-corrupt-bin',
      'arch-bad-identity',
      'arch-meta-bad-activity',
      'arch-meta-bad-chatcount',
      'arch-meta-bad-bytes',
      'arch-missing-chunk',
      'arch-unreadable-cold',
    ]

    const database = {
      characters: [
        makeChar('arch-healthy', [{ id: 'c0', name: 'C0', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'user', data: 'ok', time: ninetyDaysAgo }] }]),
        makeChar('arch-corrupt-bin', [{ id: 'c1', name: 'C1', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'user', data: 'a', time: ninetyDaysAgo }] }]),
        makeChar('arch-bad-identity', [{ id: 'c2', name: 'C2', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'user', data: 'b', time: ninetyDaysAgo }] }]),
        makeChar('arch-meta-bad-activity', [{ id: 'c3a', name: 'C3a', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'user', data: 'c1', time: ninetyDaysAgo }] }]),
        makeChar('arch-meta-bad-chatcount', [{ id: 'c3b', name: 'C3b', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'user', data: 'c2', time: ninetyDaysAgo }] }]),
        makeChar('arch-meta-bad-bytes', [{ id: 'c3c', name: 'C3c', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'user', data: 'c3', time: ninetyDaysAgo }] }]),
        makeChar('arch-missing-chunk', [{ id: 'c5', name: 'C5', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'user', data: 'chunked', time: ninetyDaysAgo }] }]),
        makeChar('arch-unreadable-cold', [{ id: 'c4', name: 'C4', lastDate: ninetyDaysAgo, localLore: [], note: '', message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${MISSING_COLD_KEY}` }] }]),
      ],
      characterOrder: archIds,
      apiType: 'openai',
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
    }

    const seed = encodeBackup([{ name: 'database.risudat', data: encodeDb(database) }])
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(seed)).ok).toBe(true)

    const stubs: Record<string, any> = {}
    for (const id of archIds) {
      const res = await client.fetch(`/api/characters/${id}/archive`, { method: 'POST' })
      expect(res.status).toBe(200)
      const body = await res.json() as any
      stubs[id] = body.stub
    }

    const beforePatch = await readDb(client)
    expect((await sendPatch(client, [
      { op: 'replace', path: '/characters', value: [] },
      { op: 'add', path: '/nodeOnlyArchivedCharacters', value: Object.values(stubs) },
    ], beforePatch.hash)).status).toBe(200)

    // Verify #132 regression guard: archiving a character with an unreadable cold-storage chat
    // MUST preserve inlayRefsVersion === INLAY_REFS_VERSION - 1 (2).
    const coldMeta = withSqlite(srv.cwd, (db) => {
      const row = db.prepare('SELECT value FROM kv WHERE key = ?')
        .get(`archive-meta/arch-unreadable-cold/${stubs['arch-unreadable-cold'].archivedAt}`) as { value: Buffer }
      return JSON.parse(row.value.toString('utf-8'))
    })
    expect(coldMeta.inlayRefsVersion).toBe(2)

    // Warm the stats cache on healthy archives first to prove content-hash cache invalidation on later corruption!
    const healthyAct = await (await client.fetch('/api/db/stats/characters?view=activity')).json() as any
    for (const id of [
      'arch-healthy', 'arch-corrupt-bin', 'arch-bad-identity',
      'arch-meta-bad-activity', 'arch-meta-bad-chatcount', 'arch-meta-bad-bytes', 'arch-missing-chunk',
    ]) {
      expect(healthyAct.characters.find((c: any) => c.chaId === id)?.recentActivity).toBe(ninetyDaysAgo)
    }
    expect(healthyAct.characters.find((c: any) => c.chaId === 'arch-unreadable-cold')).toEqual({
      chaId: 'arch-unreadable-cold',
      archivedAt: stubs['arch-unreadable-cold'].archivedAt,
      recentActivity: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })

    // Case 1: Corrupt binary bytes in archive payload while archive-meta still holds valid recentActivity.
    withSqlite(srv.cwd, (db) => {
      db.prepare('UPDATE kv SET value = ? WHERE key = ?').run(
        Buffer.from('corrupt-binary-garbage'),
        `archive/arch-corrupt-bin/${stubs['arch-corrupt-bin'].archivedAt}`,
      )
    })

    // Case 2: Valid RisuSave binary payload, but mismatched character.chaId (schema/identity mismatch).
    const badIdentityPayload = encodeDb({
      v: 1,
      chaId: 'arch-bad-identity',
      archivedAt: stubs['arch-bad-identity'].archivedAt,
      character: {
        chaId: 'wrong-cha-id',
        name: 'Impostor',
        chats: [],
      },
    })
    withSqlite(srv.cwd, (db) => {
      db.prepare('UPDATE kv SET value = ? WHERE key = ?').run(
        badIdentityPayload,
        `archive/arch-bad-identity/${stubs['arch-bad-identity'].archivedAt}`,
      )
    })

    // Case 3a/3b/3c: Intact payload, independently tampering recentActivity, chatCount, and bytes.
    const tamperMeta = (id: string, mutate: (meta: any) => void) => {
      const key = `archive-meta/${id}/${stubs[id].archivedAt}`
      withSqlite(srv.cwd, (db) => {
        const row = db.prepare('SELECT value FROM kv WHERE key = ?').get(key) as { value: Buffer }
        const meta = JSON.parse(row.value.toString('utf-8'))
        mutate(meta)
        db.prepare('UPDATE kv SET value = ? WHERE key = ?').run(
          Buffer.from(JSON.stringify(meta), 'utf-8'),
          key,
        )
      })
    }
    tamperMeta('arch-meta-bad-activity', (meta) => { meta.recentActivity = ninetyDaysAgo - 1_000 })
    tamperMeta('arch-meta-bad-chatcount', (meta) => { meta.chatCount = 99 })
    tamperMeta('arch-meta-bad-bytes', (meta) => { meta.bytes = (meta.bytes ?? 1) + 42 })

    // Case 4: Chunked archive payload with missing backing chunk row -> kvGet throws TypeError internally,
    // yet stats endpoints must NOT 500 and must fail closed only for this character.
    const missingChunkKey = `archive/arch-missing-chunk/${stubs['arch-missing-chunk'].archivedAt}`
    withSqlite(srv.cwd, (db) => {
      db.prepare('INSERT INTO manifest_chunks (manifest_key, seq, hash) VALUES (?, 0, ?)').run(
        missingChunkKey,
        'deadbeef00000000000000000000000000000000000000000000000000000000',
      )
      db.prepare('UPDATE kv SET value = ? WHERE key = ?').run(CHUNK_MARKER, missingChunkKey)
    })

    // Both reactivation failures must return HTTP 400 ARCHIVE_PAYLOAD_INVALID.
    const actFail1 = await client.fetch('/api/characters/arch-corrupt-bin/activate', { method: 'POST' })
    expect(actFail1.status).toBe(400)
    expect((await actFail1.json() as any).code).toBe('ARCHIVE_PAYLOAD_INVALID')

    const actFail2 = await client.fetch('/api/characters/arch-bad-identity/activate', { method: 'POST' })
    expect(actFail2.status).toBe(400)
    expect((await actFail2.json() as any).code).toBe('ARCHIVE_PAYLOAD_INVALID')

    // Verify BOTH ?view=activity AND ?view=size return HTTP 200, keep arch-healthy intact, and
    // fail closed every corrupt / mismatched / missing-chunk archive as ARCHIVE_UNAVAILABLE.
    const finalActRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(finalActRes.status).toBe(200)
    const finalAct = await finalActRes.json() as any
    const actMap = new Map(finalAct.characters.map((c: any) => [c.chaId, c]))
    expect(actMap.get('arch-healthy')).toEqual({
      chaId: 'arch-healthy',
      archivedAt: stubs['arch-healthy'].archivedAt,
      recentActivity: ninetyDaysAgo,
    })
    for (const id of [
      'arch-corrupt-bin', 'arch-bad-identity',
      'arch-meta-bad-activity', 'arch-meta-bad-chatcount', 'arch-meta-bad-bytes', 'arch-missing-chunk',
    ]) {
      expect(actMap.get(id)).toEqual({
        chaId: id,
        archivedAt: stubs[id].archivedAt,
        recentActivity: null,
        unavailable: 'ARCHIVE_UNAVAILABLE',
      })
    }
    expect(actMap.get('arch-unreadable-cold')).toEqual({
      chaId: 'arch-unreadable-cold',
      archivedAt: stubs['arch-unreadable-cold'].archivedAt,
      recentActivity: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })

    const finalSizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(finalSizeRes.status).toBe(200)
    const finalSize = await finalSizeRes.json() as any
    const sizeMap = new Map(finalSize.characters.map((c: any) => [c.chaId, c]))
    expect(sizeMap.get('arch-healthy')?.totalBytes).toBeGreaterThan(0)
    for (const id of [
      'arch-corrupt-bin', 'arch-bad-identity',
      'arch-meta-bad-activity', 'arch-meta-bad-chatcount', 'arch-meta-bad-bytes', 'arch-missing-chunk',
    ]) {
      expect(sizeMap.get(id)).toEqual({
        chaId: id,
        archivedAt: stubs[id].archivedAt,
        totalBytes: null,
        unavailable: 'ARCHIVE_UNAVAILABLE',
      })
    }
    expect(sizeMap.get('arch-unreadable-cold')).toEqual({
      chaId: 'arch-unreadable-cold',
      archivedAt: stubs['arch-unreadable-cold'].archivedAt,
      totalBytes: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })
  })

  test('cold path expands whole-character cold storage read-only before first DB open, matches post-open activity & size identically, and fails closed on broken cold characters while preserving shared-asset attribution', async () => {
    const now = Date.now()
    const ninetyOneDaysAgo = now - 91 * DAY_MS
    const fortyDaysAgo = now - 40 * DAY_MS
    const longKoreanDesc = '한글'.repeat(48_000)
    const sharedAssetBytes = Buffer.alloc(4_321, 0x55)

    const seed = createSeedBackup({
      characterCount: 0,
      coldStorageCharacters: [
        {
          name: 'LegacyCold',
          coldKey: 'legacy-cold-key',
          fullData: {
            character: {
              chaId: 'cold-char-legacy-cold-key',
              type: 'character',
              name: 'LegacyCold',
              desc: longKoreanDesc,
              firstMessage: 'hi',
              image: '',
              lastInteraction: ninetyOneDaysAgo,
              chats: [{
                name: 'Chat 1',
                note: '',
                localLore: [],
                message: [{ role: 'user', data: 'old message', time: ninetyOneDaysAgo }],
              }],
            },
          },
        },
        {
          name: 'ModernCold',
          coldKey: 'modern-cold-key',
          skeleton: { lastInteraction: fortyDaysAgo },
          fullData: {
            character: {
              chaId: 'cold-char-modern-cold-key',
              type: 'character',
              name: 'ModernCold',
              desc: longKoreanDesc,
              firstMessage: 'hello',
              image: '',
              lastInteraction: ninetyOneDaysAgo,
              trashTime: ninetyOneDaysAgo,
              chats: [{
                name: 'Chat 1',
                note: '',
                localLore: [],
                message: [{ role: 'user', data: 'older message', time: ninetyOneDaysAgo }],
              }],
            },
          },
        },
        {
          name: 'BrokenMissingCold',
          coldKey: 'missing-cold-key',
          fullData: null,
        },
        {
          name: 'BrokenMismatchCold',
          coldKey: 'mismatch-cold-key',
          fullData: {
            character: {
              chaId: 'wrong-character-id',
              type: 'character',
              name: 'Wrong',
              chats: [],
            },
          },
        },
      ],
    })

    // Unpack seed backup and write raw database.bin + coldstorage/<key>.json directly into SQLite
    // BEFORE first DB open so stats run strictly on the cold path.
    const entries = decodeBackup(seed)
    const dbEntry = entries.find((e) => e.name === 'database.risudat')!
    const dbObj = await utils.decodeRisuSave(dbEntry.data) as any
    // Attach a shared image to BrokenMissingCold's stub and add a normal trailing character sharing it.
    const brokenStub = dbObj.characters.find((c: any) => c.chaId === 'cold-char-missing-cold-key')
    brokenStub.image = 'assets/shared-cold.png'
    dbObj.characters.push({
      chaId: 'trailing-owner',
      type: 'character',
      name: 'Trailing',
      desc: 'shares asset with broken cold stub',
      firstMessage: 'yo',
      image: 'assets/shared-cold.png',
      lastInteraction: fortyDaysAgo,
      chats: [{ id: 'trail-chat-0', name: 'Chat', note: '', localLore: [], message: [{ role: 'user', data: 'hi', time: fortyDaysAgo }] }],
      chatPage: 0,
    })

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    withSqlite(srv.cwd, (db) => {
      const insert = db.prepare('INSERT OR REPLACE INTO kv (key, value) VALUES (?, ?)')
      insert.run('database/database.bin', encodeDb(dbObj))
      insert.run('assets/shared-cold.png', sharedAssetBytes)
      for (const e of entries) {
        if (e.name.startsWith('coldstorage/')) {
          insert.run(e.name, e.data)
        }
      }
    })

    // Pre-open ?view=activity and ?view=size on cold path (never opens/mutates DB).
    const preActRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(preActRes.status).toBe(200)
    const preAct = await preActRes.json() as any
    const preActMap = new Map(preAct.characters.map((c: any) => [c.chaId, c]))
    expect(preActMap.get('cold-char-legacy-cold-key')).toEqual({
      chaId: 'cold-char-legacy-cold-key',
      archivedAt: null,
      recentActivity: ninetyOneDaysAgo,
    })
    expect(preActMap.get('cold-char-modern-cold-key')).toEqual({
      chaId: 'cold-char-modern-cold-key',
      archivedAt: null,
      recentActivity: fortyDaysAgo,
    })
    expect(preActMap.get('cold-char-missing-cold-key')).toEqual({
      chaId: 'cold-char-missing-cold-key',
      archivedAt: null,
      recentActivity: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })
    expect(preActMap.get('cold-char-mismatch-cold-key')).toEqual({
      chaId: 'cold-char-mismatch-cold-key',
      archivedAt: null,
      recentActivity: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })

    const preSizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(preSizeRes.status).toBe(200)
    const preSize = await preSizeRes.json() as any
    const preSizeMap = new Map(preSize.characters.map((c: any) => [c.chaId, c]))
    expect(preSizeMap.get('cold-char-legacy-cold-key').totalBytes).toBeGreaterThan(280_000)
    expect(preSizeMap.get('cold-char-modern-cold-key').totalBytes).toBeGreaterThan(280_000)
    expect(preSizeMap.get('cold-char-missing-cold-key')).toEqual({
      chaId: 'cold-char-missing-cold-key',
      archivedAt: null,
      totalBytes: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })
    expect(preSizeMap.get('cold-char-mismatch-cold-key')).toEqual({
      chaId: 'cold-char-mismatch-cold-key',
      archivedAt: null,
      totalBytes: null,
      unavailable: 'COLD_STORAGE_UNAVAILABLE',
    })
    // Trailing character MUST NOT absorb the shared asset owned by the earlier broken cold stub.
    const trailingPreBytes = preSizeMap.get('trailing-owner').totalBytes as number
    expect(trailingPreBytes).toBeLessThan(sharedAssetBytes.length)

    // Legacy `.json` cold keys MUST remain untouched in KV after read-only pre-open stats.
    const legacyKeysIntact = withSqlite(srv.cwd, (db) => [
      'coldstorage/legacy-cold-key.json',
      'coldstorage/modern-cold-key.json',
    ].every((k) => Boolean(db.prepare('SELECT 1 FROM kv WHERE key = ?').get(k))))
    expect(legacyKeysIntact).toBe(true)

    // Now trigger first DB load via /api/read (runs restoreColdStorageCharactersInDb + dedupeCharacterAndChatIds).
    await readDb(client)

    const postActRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(postActRes.status).toBe(200)
    const postAct = await postActRes.json() as any
    const postActMap = new Map(postAct.characters.map((c: any) => [c.chaId, c]))
    expect(postActMap.get('cold-char-legacy-cold-key')).toEqual(preActMap.get('cold-char-legacy-cold-key'))
    expect(postActMap.get('cold-char-modern-cold-key')).toEqual(preActMap.get('cold-char-modern-cold-key'))

    const postSizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(postSizeRes.status).toBe(200)
    const postSize = await postSizeRes.json() as any
    const postSizeMap = new Map(postSize.characters.map((c: any) => [c.chaId, c]))
    expect(postSizeMap.get('cold-char-legacy-cold-key')).toEqual(preSizeMap.get('cold-char-legacy-cold-key'))
    expect(postSizeMap.get('cold-char-modern-cold-key')).toEqual(preSizeMap.get('cold-char-modern-cold-key'))
    expect(postSizeMap.get('trailing-owner').totalBytes).toBe(trailingPreBytes)
  })

  test('cold chats lacking lastDate produce identical ?view=size byte counts before and after GET /api/chat-content for both legacy Array and Object payloads', async () => {
    const now = Date.now()
    const msgTimeArr = now - 55 * DAY_MS
    const msgTimeObj = now - 35 * DAY_MS
    const KEY_ARR = 'size-parity-arr'
    const KEY_OBJ = 'size-parity-obj'
    const KEY_UNDATED = 'size-parity-undated'

    const database = {
      characters: [{
        chaId: 'cold-chat-size-parity',
        type: 'character',
        name: 'Cold Chat Size Parity',
        desc: 'tests byte parity before and after chat-content restore',
        firstMessage: 'hi',
        image: '',
        lastInteraction: now - 90 * DAY_MS,
        chats: [
          {
            id: 'chat-arr',
            name: 'Legacy Array NoDate',
            note: '',
            localLore: [],
            message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${KEY_ARR}`, time: now }],
          },
          {
            id: 'chat-obj',
            name: 'Object NoDate',
            note: '',
            localLore: [],
            message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${KEY_OBJ}`, time: now }],
          },
          {
            id: 'chat-undated',
            name: 'Undated Cold',
            note: '',
            localLore: [],
            message: [{ role: 'char', data: `${COLD_STORAGE_HEADER}${KEY_UNDATED}`, time: now }],
          },
        ],
        chatPage: 0,
      }],
      characterOrder: ['cold-chat-size-parity'],
    }

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    withSqlite(srv.cwd, (db) => {
      const insert = db.prepare('INSERT OR REPLACE INTO kv (key, value) VALUES (?, ?)')
      insert.run('database/database.bin', encodeDb(database))
      insert.run(`coldstorage/${KEY_ARR}.json`, Buffer.from(JSON.stringify([
        { role: 'user', data: '가나다라'.repeat(200), time: msgTimeArr },
      ]), 'utf-8'))
      insert.run(`coldstorage/${KEY_OBJ}.json`, Buffer.from(JSON.stringify({
        message: [{ role: 'user', data: '마바사아'.repeat(200), time: msgTimeObj }],
        scriptstate: { a: '1' },
      }), 'utf-8'))
      insert.run(`coldstorage/${KEY_UNDATED}.json`, Buffer.from(JSON.stringify({
        message: [{ role: 'user', data: 'undated message' }],
      }), 'utf-8'))
    })

    // Warm DB cache first, then measure ?view=size BEFORE opening any cold chats.
    await readDb(client)
    const preSize = await (await client.fetch('/api/db/stats/characters?view=size')).json() as any
    const preBytes = preSize.characters.find((c: any) => c.chaId === 'cold-chat-size-parity')?.totalBytes as number
    expect(preBytes).toBeGreaterThan(0)

    // Open all 3 cold chats via GET /api/chat-content to trigger restoreColdStorageChat.
    for (const [idx, chatId] of ['chat-arr', 'chat-obj', 'chat-undated'].entries()) {
      const res = await client.fetch(`/api/chat-content/cold-chat-size-parity/${idx}`, {
        headers: { 'x-chat-id': chatId },
      })
      expect(res.status).toBe(200)
    }

    // Post-open ?view=size MUST match pre-open byte-for-byte.
    const postSize = await (await client.fetch('/api/db/stats/characters?view=size')).json() as any
    const postBytes = postSize.characters.find((c: any) => c.chaId === 'cold-chat-size-parity')?.totalBytes as number
    expect(postBytes).toBe(preBytes)
  })

  test('strict archive-meta schema validation rejects unsupported v and wrong field types while allowing omitted legacy optional fields', async () => {
    const now = Date.now()
    const ninetyDaysAgo = now - 90 * DAY_MS
    const sharedBytes = Buffer.alloc(5_000, 0x61)

    const archIds = [
      'meta-bad-v99',
      'meta-bad-bytes-str',
      'meta-bad-chatcount-str',
      'meta-bad-activity-str',
      'meta-legacy-omitted',
      'meta-v99-fallback-owner',
    ]
    const database = {
      characters: archIds.map((chaId) => ({
        chaId,
        type: 'character',
        name: chaId,
        desc: 'strict archive meta test',
        firstMessage: 'hi',
        image: (chaId === 'meta-bad-v99' || chaId === 'meta-v99-fallback-owner')
          ? 'assets/v99-shared.png'
          : (chaId === 'meta-bad-bytes-str' || chaId === 'meta-legacy-omitted')
            ? 'assets/bad-type-shared.png'
            : '',
        lastInteraction: ninetyDaysAgo,
        chats: [{
          id: `${chaId}-chat-0`,
          name: 'Chat 0',
          note: '',
          localLore: [],
          lastDate: ninetyDaysAgo,
          message: [{ role: 'user', data: 'old', time: ninetyDaysAgo }],
        }],
        chatPage: 0,
      })),
      characterOrder: [...archIds],
    }

    const seed = encodeBackup([
      { name: 'database.risudat', data: encodeDb(database) },
      { name: 'v99-shared.png', data: sharedBytes },
      { name: 'bad-type-shared.png', data: sharedBytes },
    ])

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(seed)).ok).toBe(true)

    const stubs: Record<string, any> = {}
    for (const id of archIds) {
      const res = await client.fetch(`/api/characters/${id}/archive`, { method: 'POST' })
      expect(res.status).toBe(200)
      stubs[id] = (await res.json() as any).stub
    }

    const beforePatch = await readDb(client)
    expect((await sendPatch(client, [
      { op: 'replace', path: '/characters', value: [] },
      { op: 'add', path: '/nodeOnlyArchivedCharacters', value: archIds.map((id) => stubs[id]) },
    ], beforePatch.hash)).status).toBe(200)

    const mutateMeta = (id: string, fn: (m: any) => void) => {
      const key = `archive-meta/${id}/${stubs[id].archivedAt}`
      withSqlite(srv.cwd, (db) => {
        const row = db.prepare('SELECT value FROM kv WHERE key = ?').get(key) as { value: Buffer }
        const meta = JSON.parse(row.value.toString('utf-8'))
        fn(meta)
        db.prepare('UPDATE kv SET value = ? WHERE key = ?').run(Buffer.from(JSON.stringify(meta), 'utf-8'), key)
      })
    }

    mutateMeta('meta-bad-v99', (m) => { m.v = 99 })
    mutateMeta('meta-bad-bytes-str', (m) => { m.bytes = '12' })
    mutateMeta('meta-bad-chatcount-str', (m) => { m.chatCount = '4' })
    mutateMeta('meta-bad-activity-str', (m) => { m.recentActivity = '42' })
    mutateMeta('meta-legacy-omitted', (m) => {
      delete m.v
      delete m.bytes
      delete m.chatCount
      delete m.recentActivity
      delete m.chatIds
    })

    const actRes = await client.fetch('/api/db/stats/characters?view=activity')
    expect(actRes.status).toBe(200)
    const actBody = await actRes.json() as any
    const actMap = new Map(actBody.characters.map((c: any) => [c.chaId, c]))

    for (const badId of ['meta-bad-v99', 'meta-bad-bytes-str', 'meta-bad-chatcount-str', 'meta-bad-activity-str']) {
      expect(actMap.get(badId)).toEqual({
        chaId: badId,
        archivedAt: stubs[badId].archivedAt,
        recentActivity: null,
        unavailable: 'ARCHIVE_UNAVAILABLE',
      })
    }
    expect(actMap.get('meta-legacy-omitted')).toEqual({
      chaId: 'meta-legacy-omitted',
      archivedAt: stubs['meta-legacy-omitted'].archivedAt,
      recentActivity: ninetyDaysAgo,
    })

    const sizeRes = await client.fetch('/api/db/stats/characters?view=size')
    expect(sizeRes.status).toBe(200)
    const sizeBody = await sizeRes.json() as any
    const sizeMap = new Map(sizeBody.characters.map((c: any) => [c.chaId, c]))

    for (const badId of ['meta-bad-v99', 'meta-bad-bytes-str', 'meta-bad-chatcount-str', 'meta-bad-activity-str']) {
      expect(sizeMap.get(badId)).toEqual({
        chaId: badId,
        archivedAt: stubs[badId].archivedAt,
        totalBytes: null,
        unavailable: 'ARCHIVE_UNAVAILABLE',
      })
    }
    // Invalid-type meta (bytes: "12") MUST NOT claim bad-type-shared.png, so subsequent valid archive inherits it.
    expect(sizeMap.get('meta-legacy-omitted').totalBytes).toBeGreaterThan(sharedBytes.length)
    // Unsupported v: 99 meta MUST NOT blindly claim v99-shared.png, so the subsequent archived owner receives it.
    expect(sizeMap.get('meta-v99-fallback-owner').totalBytes).toBeGreaterThan(sharedBytes.length)
  })

  test.each(['assets/owner.png', 'remotes/owner.local.bin'])('refreshes stats when only %s is replaced', async (key) => {
    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    const db = {
      characters: [{ chaId: 'owner', type: 'character', name: 'Owner', image: 'assets/owner.png', chats: [] }],
      characterOrder: ['owner'],
    }
    expect((await client.importBackup(encodeBackup([{ name: 'database.risudat', data: encodeDb(db) }]))).ok).toBe(true)
    const write = (path: string, bytes: number) => client.fetch('/api/write', {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'file-path': hex(path) },
      body: new Uint8Array(bytes),
    })
    const stats = async (view: 'size' | 'revision') => {
      const res = await client.fetch(`/api/db/stats/characters?view=${view}`)
      expect(res.status).toBe(200)
      return await res.json() as { epoch: string; revision: number; characters: Array<{ totalBytes: number }> }
    }

    expect((await write(key, 32)).status).toBe(200)
    const before = await stats('size')
    expect((await write('drafts/unrelated', 256)).status).toBe(200)
    expect((await stats('revision')).revision).toBe(before.revision)

    const saved = await write(key, 4096)
    expect(saved.status).toBe(200)
    const probe = await stats('revision')
    const after = await stats('size')
    expect(after.characters[0].totalBytes - before.characters[0].totalBytes).toBe(4096 - 32)
    expect(probe.epoch).toBe(before.epoch)
    expect(probe.revision).toBeGreaterThan(before.revision)
    expect(saved.headers.get('x-character-stats-revision')).toBe(String(probe.revision))
    expect(saved.headers.get('x-character-stats-epoch')).toBe(probe.epoch)
    expect(after.revision).toBe(probe.revision)
  })

  test('GET /api/db/stats/characters?view=revision returns lightweight epoch/revision and bumps on external POST /api/chat-content', async () => {
    const now = Date.now()
    const sixtyFiveDaysAgo = now - 65 * DAY_MS

    const database = {
      characters: [{
        chaId: 'ext-rev-char',
        type: 'character',
        name: 'External Write Target',
        desc: 'rev check',
        firstMessage: 'hi',
        image: '',
        lastInteraction: sixtyFiveDaysAgo,
        chats: [{
          id: 'ext-chat-0',
          name: 'Chat 0',
          note: '',
          localLore: [],
          lastDate: sixtyFiveDaysAgo,
          message: [{ role: 'user', data: 'old', time: sixtyFiveDaysAgo }],
        }],
        chatPage: 0,
      }],
      characterOrder: ['ext-rev-char'],
    }

    const srv = await spawnServer()
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)
    expect((await client.importBackup(encodeBackup([{ name: 'database.risudat', data: encodeDb(database) }]))).ok).toBe(true)

    const revBeforeRes = await client.fetch('/api/db/stats/characters?view=revision')
    expect(revBeforeRes.status).toBe(200)
    expect(revBeforeRes.headers.get('cache-control')).toBe('no-store')
    const revBefore = await revBeforeRes.json() as { view: string; epoch: string; revision: number }
    expect(revBefore.view).toBe('revision')
    expect(typeof revBefore.epoch).toBe('string')
    expect(revBefore.epoch.length).toBeGreaterThan(0)
    expect(revBeforeRes.headers.get('x-character-stats-epoch')).toBe(revBefore.epoch)
    expect(Number(revBeforeRes.headers.get('x-character-stats-revision'))).toBe(revBefore.revision)

    // External direct POST /api/chat-content updates chat activity and bumps revision before responding.
    const updatedChat = {
      id: 'ext-chat-0',
      name: 'Chat 0',
      note: '',
      localLore: [],
      lastDate: now,
      message: [
        { role: 'user', data: 'old', time: sixtyFiveDaysAgo },
        { role: 'user', data: 'new external write', time: now },
      ],
    }
    const postRes = await client.fetch('/api/chat-content/ext-rev-char/0', {
      method: 'POST',
      headers: {
        'content-type': 'application/octet-stream',
        'x-chat-id': 'ext-chat-0',
      },
      body: new Uint8Array(encodeDb(updatedChat)),
    })
    expect(postRes.status).toBe(200)
    const postRev = Number(postRes.headers.get('x-character-stats-revision'))
    expect(postRev).toBeGreaterThan(revBefore.revision)

    const revAfterRes = await client.fetch('/api/db/stats/characters?view=revision')
    expect(revAfterRes.status).toBe(200)
    const revAfter = await revAfterRes.json() as { view: string; epoch: string; revision: number }
    expect(revAfter.epoch).toBe(revBefore.epoch)
    expect(revAfter.revision).toBe(postRev)

    const actAfter = await (await client.fetch('/api/db/stats/characters?view=activity')).json() as any
    expect(actAfter.characters).toEqual([
      { chaId: 'ext-rev-char', archivedAt: null, recentActivity: now },
    ])
  })
})
