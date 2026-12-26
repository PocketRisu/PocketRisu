/**
 * Chunking lifecycle integration tests.
 *
 * Boots a real server with a LOW chunk threshold (POCKETRISU_CHUNK_THRESHOLD)
 * so the DB blob actually chunks, then drives the full lifecycle over HTTP:
 *   import (chunks) → stats (chunk-aware) → export → re-import (round-trip) →
 *   snapshots/limits → optimize/gc, plus the save-folder import paths.
 *
 * The default compat fixtures use tiny DBs (< 16 MB) that never chunk, so this
 * is the only suite that exercises the chunked path through db.cjs + server.cjs
 * end-to-end — exactly the wiring the unit tests can't reach.
 */
import { describe, test, expect, afterAll } from 'vitest'
import { spawn, type ChildProcess } from 'node:child_process'
import { mkdir, writeFile, unlink } from 'node:fs/promises'
import { existsSync } from 'node:fs'
import { createRequire } from 'node:module'
import { createServer } from 'node:net'
import path from 'node:path'
import { zipSync } from 'fflate'
import { Packr } from 'msgpackr'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'
import { createSeedBackup } from './helpers/seed.js'
import { encodeBackup } from './helpers/encode.js'
import { decodeBackup } from './helpers/decode.js'
import { decodeRisuDat } from './helpers/normalize.js'

const require = createRequire(import.meta.url)
const { calculateHash, normalizeJSON } = require('../../server/node/utils.cjs') as {
  calculateHash: (node: unknown) => number
  normalizeJSON: (value: unknown) => unknown
}

const SERVER_SCRIPT = path.resolve(import.meta.dirname, '..', '..', 'server', 'node', 'server.cjs')
const CHUNK_GC_PRELOAD = path.resolve(import.meta.dirname, 'helpers', 'slow-chunk-gc-preload.cjs')

async function waitForFile(filePath: string, timeoutMs = 5000): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (!existsSync(filePath)) {
    if (Date.now() > deadline) throw new Error(`Timed out waiting for ${filePath}`)
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
}

function dbBlobFromExport(exported: Buffer): Buffer {
  const entry = decodeBackup(exported).find((e) => e.name === 'database.risudat')
  if (!entry) throw new Error('export has no database.risudat')
  return entry.data
}

// Chunk anything larger than 4 KB so a normal seed DB chunks.
const CHUNK_ENV = { POCKETRISU_CHUNK_THRESHOLD: '4096' }

const servers: ServerHandle[] = []
const extraChildren: ChildProcess[] = []
afterAll(async () => {
  await Promise.allSettled(extraChildren.map((child) => stopChild(child)))
  await Promise.allSettled(servers.map((s) => s.cleanup()))
})

async function stopChild(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null) return
  child.kill('SIGTERM')
  await new Promise<void>((resolve) => {
    const timer = setTimeout(() => {
      if (child.exitCode === null) child.kill('SIGKILL')
      resolve()
    }, 3000)
    child.once('exit', () => { clearTimeout(timer); resolve() })
  })
}

async function getFreePort(): Promise<number> {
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

async function startServerOnExistingDir(
  cwd: string,
  extraEnv: Record<string, string> = {},
): Promise<{ port: number; child: ChildProcess }> {
  const port = await getFreePort()
  const child = spawn(process.execPath, [SERVER_SCRIPT], {
    cwd,
    env: { ...process.env, PORT: String(port), NODE_ENV: 'test', ...CHUNK_ENV, ...extraEnv },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  extraChildren.push(child)
  let stderrBuf = ''
  child.stderr?.on('data', (chunk: Buffer) => { stderrBuf += chunk.toString() })

  await new Promise<void>((resolve, reject) => {
    const timeout = setTimeout(() => {
      reject(new Error(`Restarted server did not start within 10 s.\nstderr: ${stderrBuf}`))
    }, 10_000)
    child.stdout?.on('data', (chunk: Buffer) => {
      if (chunk.toString().includes('[Server]') && chunk.toString().includes('server is running')) {
        clearTimeout(timeout)
        resolve()
      }
    })
    child.once('error', (err) => { clearTimeout(timeout); reject(err) })
    child.once('exit', (code) => {
      clearTimeout(timeout)
      reject(new Error(`Restarted server exited early with code ${code}.\nstderr: ${stderrBuf}`))
    })
  })
  return { port, child }
}

async function boot(extraEnv: Record<string, string> = {}): Promise<{ client: RisuClient; srv: ServerHandle }> {
  const srv = await spawnServer({ env: { ...CHUNK_ENV, ...extraEnv } })
  servers.push(srv)
  const client = await createClient(srv.port, srv.password)
  return { client, srv }
}

// A .bin backup whose DB comfortably exceeds the 4 KB threshold and spans
// several CDC chunks (avg ~16 KB, max 64 KB).
function oversizedSeed(): Buffer {
  return createSeedBackup({ characterCount: 5, chatsPerCharacter: 2, messagesPerChat: 1000 })
}

// Raw database.risudat blob (~400 KB) — used by the save-folder import paths,
// which feed hex-named files rather than a .bin backup.
const MAGIC_RAW = Buffer.from([0, 82, 73, 83, 85, 83, 65, 86, 69, 0, 7])
const packr = new Packr({ useRecords: false })
// salt makes two blobs differ so a snapshot of one has chunks the other lacks.
function bigDbBlob(salt = ''): Buffer {
  const characters = Array.from({ length: 5 }, (_, ci) => ({
    name: `Char${ci}`, chaId: `c${ci}`, type: 'character', chatPage: 0, image: '', desc: 'x', firstMessage: 'hi',
    chats: [{
      id: `chat${ci}`, name: 'c', lastDate: 0, localLore: [], scriptstate: {}, note: '',
      message: Array.from({ length: 2000 }, (_, mi) => ({ role: mi % 2 ? 'char' : 'user', data: `msg ${mi} of char ${ci} ${salt} ${'x'.repeat(20)}` })),
    }],
  }))
  const database = { characters, apiType: 'openai', personas: [{ name: 'D', icon: '', personaPrompt: '' }], botPresets: [], botPresetsId: 0, selectedCharacter: 0 }
  return Buffer.concat([MAGIC_RAW, packr.encode(database)])
}
const DB_BLOB_HEX = Buffer.from('database/database.bin', 'utf-8').toString('hex')
function saveFolderZip(blob: Buffer): Buffer {
  return Buffer.from(zipSync({ [DB_BLOB_HEX]: new Uint8Array(blob) }))
}
async function uploadZip(client: RisuClient, blob: Buffer): Promise<Response> {
  return client.fetch('/api/migrate/save-folder/upload', {
    method: 'POST',
    headers: { 'content-type': 'application/zip' },
    body: new Uint8Array(saveFolderZip(blob)),
  })
}

// Each ZIP replacement snapshots the old DB even during the backup cooldown.
// Release those references on the test server to create actual orphan chunks.
async function removeImportSnapshots(client: RisuClient): Promise<void> {
  const res = await client.fetch('/api/db/snapshots')
  expect(res.status).toBe(200)
  const { snapshots } = await res.json() as { snapshots: Array<{ key: string }> }
  expect(snapshots.length).toBeGreaterThan(0)
  for (const { key } of snapshots) {
    const del = await client.fetch(`/api/db/snapshots?key=${encodeURIComponent(key)}`, { method: 'DELETE' })
    expect(del.status).toBe(200)
  }
}

async function getStats(client: RisuClient): Promise<any> {
  const res = await client.fetch('/api/db/stats')
  expect(res.status).toBe(200)
  return res.json()
}

describe('chunking lifecycle (real server, low threshold)', () => {
  test('importing an oversized DB chunks the blob through the real server', async () => {
    const { client } = await boot()
    const r = await client.importBackup(oversizedSeed())
    expect(r.ok).toBe(true)

    const s = await getStats(client)
    expect(s.chunks.liveChunked).toBe(true)
    expect(s.chunks.count).toBeGreaterThan(1)
    expect(s.chunks.bytes).toBeGreaterThan(0)
  })

  test('chunked DB exports to standard .bin and round-trips into a fresh server', async () => {
    const { client } = await boot()
    await client.importBackup(oversizedSeed())

    const exported = await client.exportBackup()
    expect(exported.byteLength).toBeGreaterThan(4096)

    const { client: client2 } = await boot()
    const r2 = await client2.importBackup(exported)
    expect(r2.ok).toBe(true)

    const s2 = await getStats(client2)
    expect(s2.chunks.liveChunked).toBe(true)
    const charRes = await client2.fetch('/api/db/stats/characters')
    expect(charRes.status).toBe(200)
    const chars = await charRes.json()
    expect(chars.characters.length).toBeGreaterThanOrEqual(5)
  })

  test('a chunked snapshot reports a real footprint, not the 13-byte marker', async () => {
    // No backup cooldown so the 2nd import snapshots the 1st (chunked) DB.
    const { client } = await boot({ POCKETRISU_BACKUP_INTERVAL_MS: '0' })
    expect((await uploadZip(client, bigDbBlob('AAA'))).status).toBe(200) // v1 chunked
    expect((await uploadZip(client, bigDbBlob('BBB'))).status).toBe(200) // snapshots v1, then v2

    const snaps = await (await client.fetch('/api/db/snapshots')).json()
    // The vacuous-pass guard: there must actually be a snapshot to check.
    expect(snaps.snapshots.length).toBeGreaterThan(0)
    for (const sn of snaps.snapshots) {
      expect(sn.size).not.toBe(13) // 13 = CHUNK_MARKER length (the old bug)
    }
    // The chunked snapshot of v1 differs from live v2, so its footprint is real.
    const maxSize = Math.max(...snaps.snapshots.map((s: any) => s.size))
    expect(maxSize).toBeGreaterThan(1000)

    const lim = await (await client.fetch('/api/db/snapshots/limits')).json()
    expect(lim.currentBytes).toBeGreaterThan(1000)
  })

  test('optimize runs gc and reports chunksReclaimed', async () => {
    const { client } = await boot()
    await client.importBackup(oversizedSeed())

    const res = await client.fetch('/api/db/optimize', { method: 'POST' })
    expect(res.status).toBe(200)
    const body = await res.json()
    expect(body.ok).toBe(true)
    expect(typeof body.chunksReclaimed).toBe('number')
  })

  // The two save-folder import paths were where the raw-bind regressions hid.
  test('save-folder ZIP upload chunks an oversized DB blob (importHexEntries)', async () => {
    const { client } = await boot()
    const res = await uploadZip(client, bigDbBlob())
    expect(res.status).toBe(200)
    expect((await res.json()).ok).toBe(true)

    const s = await getStats(client)
    expect(s.chunks.liveChunked).toBe(true)
    expect(s.chunks.count).toBeGreaterThan(1)
  })

  test('save-folder directory import chunks an oversized DB blob (importHexFilesFromDir)', async () => {
    const { client, srv } = await boot()
    const dir = path.join(srv.cwd, 'migrate-src')
    await mkdir(dir, { recursive: true })
    await writeFile(path.join(dir, DB_BLOB_HEX), bigDbBlob())

    const res = await client.fetch('/api/migrate/save-folder/execute', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: dir }),
    })
    expect(res.status).toBe(200)
    expect((await res.json()).ok).toBe(true)

    const s = await getStats(client)
    expect(s.chunks.liveChunked).toBe(true)
    expect(s.chunks.count).toBeGreaterThan(1)
  })

  test('restoring a chunked snapshot brings its data back (recovery path)', async () => {
    const { client } = await boot({ POCKETRISU_BACKUP_INTERVAL_MS: '0' })
    await uploadZip(client, bigDbBlob('AAA')) // v1
    await uploadZip(client, bigDbBlob('BBB')) // snapshots v1 (chunked), live = v2

    // Sanity: live is currently v2, not v1.
    expect(dbBlobFromExport(await client.exportBackup()).includes(Buffer.from('BBB'))).toBe(true)

    const snaps = (await (await client.fetch('/api/db/snapshots')).json()).snapshots
    expect(snaps.length).toBeGreaterThan(0)
    const res = await client.fetch('/api/db/snapshots/restore', {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ key: snaps[0].key }), // newest = the v1 snapshot
    })
    expect(res.status).toBe(200)

    // Live is now v1 again, still chunked and valid.
    const restored = dbBlobFromExport(await client.exportBackup())
    expect(restored.includes(Buffer.from('AAA'))).toBe(true)
    expect((await getStats(client)).chunks.liveChunked).toBe(true)
  })

  test('optimize reclaims orphan chunks left by re-imports', async () => {
    const { client } = await boot()
    expect((await uploadZip(client, bigDbBlob('AAA'))).status).toBe(200)
    expect((await uploadZip(client, bigDbBlob('BBB'))).status).toBe(200)
    await removeImportSnapshots(client)

    const before = await getStats(client)
    expect(before.chunks.orphanBytes).toBeGreaterThan(0)

    const opt = await (await client.fetch('/api/db/optimize', { method: 'POST' })).json()
    expect(opt.ok).toBe(true)
    expect(opt.chunksReclaimed).toBeGreaterThan(0)

    const after = await getStats(client)
    expect(after.chunks.orphanBytes).toBeLessThan(before.chunks.orphanBytes)
  })

  test('pre-SQLite hex save folder migrates and chunks the DB blob (migrateFromSaveDir)', async () => {
    // Plant an old file-based save folder (hex-named files, no SQLite marker)
    // with an oversized database.bin before the server boots.
    const srv = await spawnServer({
      env: CHUNK_ENV,
      seedSave: async (saveDir) => {
        await writeFile(path.join(saveDir, DB_BLOB_HEX), bigDbBlob('HEX'))
      },
    })
    servers.push(srv)
    const client = await createClient(srv.port, srv.password)

    // Boot ran migrateFromSaveDir → the blob is now in SQLite, chunked.
    const s = await getStats(client)
    expect(s.chunks.liveChunked).toBe(true)
    expect(s.chunks.count).toBeGreaterThan(1)
    // And the migrated data is intact (exports the seeded content back out).
    expect(dbBlobFromExport(await client.exportBackup()).includes(Buffer.from('HEX'))).toBe(true)
  })

  test('downgrade escape: a chunked DB exports a standard blob a non-chunking server reads', async () => {
    const { client } = await boot()
    await uploadZip(client, bigDbBlob('XYZ'))
    expect((await getStats(client)).chunks.liveChunked).toBe(true)

    // The export is the full reassembled DB (not a 13-byte marker) — readable by
    // any version, including one with no chunking at all.
    const blob = dbBlobFromExport(await client.exportBackup())
    expect(blob.length).toBeGreaterThan(4096)
    expect(blob.includes(Buffer.from('XYZ'))).toBe(true)

    // Simulate an "old" server (chunking effectively off via a huge threshold):
    // it must import and store the blob raw.
    const exported = await client.exportBackup()
    const { client: oldish } = await boot({ POCKETRISU_CHUNK_THRESHOLD: '9999999999' })
    expect((await oldish.importBackup(exported)).ok).toBe(true)
    const s2 = await getStats(oldish)
    expect(s2.chunks.liveChunked).toBe(false) // stored raw, like a pre-chunking server
  })
})

describe('manual batched orphan chunk cleanup (POST /api/db/chunks/purge-orphans)', () => {
  const hex = (s: string) => Buffer.from(s, 'utf-8').toString('hex')
  const encodeDb = (data: unknown) => Buffer.concat([MAGIC_RAW, packr.encode(data)])

  // /api/db/flush authenticates via the HttpOnly session cookie issued by POST /api/session.
  async function acquireSessionCookie(client: RisuClient): Promise<string> {
    const res = await client.fetch('/api/session', { method: 'POST' })
    expect(res.status).toBe(200)
    const setCookie = res.headers.get('set-cookie') ?? ''
    const pair = setCookie.split(';')[0]
    expect(pair).toContain('risu-session=')
    return pair
  }

  async function flushDb(client: RisuClient, sessionCookie: string) {
    const res = await client.fetch('/api/db/flush', {
      method: 'POST',
      headers: { cookie: sessionCookie },
    })
    expect(res.status).toBe(200)
  }

  // High-entropy oversized blob so each upload produces ~150+ unique CDC chunks.
  function denseDbBlob(seed: number): Buffer {
    const chunk = Buffer.alloc(160_000)
    let h = (seed >>> 0) || 1
    for (let i = 0; i < chunk.length; i++) {
      h = (Math.imul(h, 1664525) + 1013904223) >>> 0
      chunk[i] = 33 + ((h >>> 24) % 90) // printable ASCII
    }
    const payload = chunk.toString('ascii')
    const characters = Array.from({ length: 6 }, (_, ci) => ({
      name: `Dense${ci}`,
      chaId: `d${ci}`,
      type: 'character',
      chatPage: 0,
      image: '',
      desc: `seed-${seed}-${ci}`,
      firstMessage: 'hi',
      chats: [{
        id: `dchat${ci}`,
        name: 'c',
        lastDate: 0,
        localLore: [],
        scriptstate: {},
        note: '',
        message: [{ role: 'user', data: payload.slice(ci * 20_000, (ci + 1) * 20_000) + `-${seed}-${ci}` }],
      }],
    }))
    const database = {
      characters,
      apiType: 'openai',
      personas: [{ name: 'D', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
      selectedCharacter: 0,
    }
    return Buffer.concat([MAGIC_RAW, packr.encode(database)])
  }

  async function readDb(client: RisuClient, sessionHeaders?: Record<string, string>) {
    const res = await client.fetch('/api/read', {
      headers: { 'file-path': DB_BLOB_HEX, ...sessionHeaders },
    })
    expect(res.status).toBe(200)
    const db = normalizeJSON(decodeRisuDat(Buffer.from(await res.arrayBuffer()))) as any
    return { db, hash: calculateHash(db).toString(16) }
  }

  function buildArchiveAndSnapshotBackup(salt: string): Buffer {
    const mkChat = (id: string, count: number, tag: string) => ({
      id,
      name: `Chat ${id}`,
      lastDate: Date.now(),
      localLore: [],
      scriptstate: {},
      note: '',
      message: Array.from({ length: count }, (_, i) => ({
        role: i % 2 ? 'char' : 'user',
        data: `${tag} msg ${i} ${salt} ` + 'padding-for-chunk-boundaries '.repeat(8),
      })),
    })
    const database = {
      characters: [
        {
          chaId: 'arch-gc',
          type: 'character',
          name: 'Archived Hero',
          desc: `archived-desc-${salt}`,
          firstMessage: 'hello from archived',
          image: 'assets/arch-gc.png',
          chats: [mkChat('arch-chat-0', 80, 'ARCH')],
          chatPage: 0,
          lastInteraction: 1000,
        },
        {
          chaId: 'keep-gc',
          type: 'character',
          name: 'Active Hero',
          desc: `active-desc-${salt}`,
          firstMessage: 'hello from active',
          image: 'assets/keep-gc.png',
          chats: [mkChat('keep-chat-0', 220, 'KEEP')],
          chatPage: 0,
          lastInteraction: 2000,
        },
      ],
      characterOrder: ['arch-gc', 'keep-gc'],
      apiType: 'openai',
      mainPrompt: '',
      jailbreak: '',
      globalNote: '',
      temperature: 80,
      maxContext: 4000,
      maxResponse: 300,
      frequencyPenalty: 70,
      PresensePenalty: 70,
      personas: [{ name: 'Default', icon: '', personaPrompt: '' }],
      botPresets: [],
      botPresetsId: 0,
      moduleIntergration: [],
      selectedCharacter: 0,
    }
    return encodeBackup([
      { name: 'database.risudat', data: encodeDb(database) },
      { name: 'arch-gc.png', data: Buffer.from('png-bytes-arch-gc') },
      { name: 'keep-gc.png', data: Buffer.from('png-bytes-keep-gc') },
    ])
  }

  test('enforces auth and active-session guards with changesData: false semantics', async () => {
    const { client, srv } = await boot()

    // Unauthenticated & invalid-token requests rejected by checkAuth.
    const noAuth = await fetch(`http://127.0.0.1:${srv.port}/api/db/chunks/purge-orphans`, {
      method: 'POST',
    })
    expect(noAuth.status).toBe(400)

    const badAuth = await fetch(`http://127.0.0.1:${srv.port}/api/db/chunks/purge-orphans`, {
      method: 'POST',
      headers: { 'risu-auth': 'not-a-valid-jwt' },
    })
    expect(badAuth.status).toBe(400)

    // Claim the write lock with tab-a.
    const claim = await client.fetch('/api/db/chunks/purge-orphans', {
      method: 'POST',
      headers: { 'x-session-id': 'tab-a', 'x-user-active': '1' },
    })
    expect(claim.status).toBe(200)

    // A second tab without takeover must be rejected by checkActiveSession (423 Locked).
    const rejected = await client.fetch('/api/db/chunks/purge-orphans', {
      method: 'POST',
      headers: { 'x-session-id': 'tab-b' },
    })
    expect(rejected.status).toBe(423)

    // Active tab-a remains valid after changesData: false cleanup.
    const stillActive = await client.fetch('/api/db/chunks/purge-orphans', {
      method: 'POST',
      headers: { 'x-session-id': 'tab-a' },
    })
    expect(stillActive.status).toBe(200)
  })

  test('reclaims orphan chunks without VACUUM, drops orphanBytes to 0, and increases sqlite.reclaimable', async () => {
    const { client } = await boot()
    expect((await uploadZip(client, bigDbBlob('V1'))).status).toBe(200)
    expect((await uploadZip(client, bigDbBlob('V2'))).status).toBe(200)
    expect((await getStats(client)).chunks.orphanBytes).toBe(0)
    await removeImportSnapshots(client)

    const before = await getStats(client)
    expect(before.chunks.liveChunked).toBe(true)
    expect(before.chunks.orphanBytes).toBeGreaterThan(0)

    const res = await client.fetch('/api/db/chunks/purge-orphans', { method: 'POST' })
    expect(res.status).toBe(200)
    const body = await res.json() as any
    expect(body.ok).toBe(true)
    expect(body.deleted).toBeGreaterThan(0)
    expect(body.bytes).toBe(before.chunks.orphanBytes)
    expect(typeof body.staleManifestRows).toBe('number')
    expect(typeof body.elapsedMs).toBe('number')

    const after = await getStats(client)
    expect(after.chunks.orphanBytes).toBe(0)
    // Freed chunk pages become SQLite freelist (reusable space) since VACUUM did not run.
    expect(after.sqlite.reclaimable).toBeGreaterThan(before.sqlite.reclaimable)

    // Live DB remains intact.
    const exported = dbBlobFromExport(await client.exportBackup())
    expect(exported.includes(Buffer.from('V2'))).toBe(true)

    // Re-running is idempotent.
    const second = await (await client.fetch('/api/db/chunks/purge-orphans', { method: 'POST' })).json() as any
    expect(second.ok).toBe(true)
    expect(second.deleted).toBe(0)
    expect(second.bytes).toBe(0)
  })

  test('concurrent /api/patch + /api/chat-content + /api/db/flush completes during batched GC and persists across restart', async () => {
    const { client, srv } = await boot({
      POCKETRISU_CHUNK_GC_BATCH_SIZE: '1',
      NODE_OPTIONS: `--require ${CHUNK_GC_PRELOAD}`,
    })
    // Retire enough previous versions for GC to span multiple batches.
    for (let i = 1; i <= 5; i++) {
      expect((await uploadZip(client, denseDbBlob(i))).status).toBe(200)
    }
    await removeImportSnapshots(client)
    const sessionCookie = await acquireSessionCookie(client)
    const before = await getStats(client)
    expect(before.chunks.orphanBytes).toBeGreaterThan(200_000)

    const initial = await readDb(client)
    const targetChar = initial.db.characters[0]
    const targetChat = targetChar.chats[0]

    const patchedChat = {
      id: targetChat.id,
      name: 'Saved During GC',
      lastDate: Date.now(),
      localLore: [],
      scriptstate: {},
      note: 'concurrent-note',
      message: [
        { role: 'user', data: 'message saved while chunk GC was running' },
        { role: 'char', data: 'reply persisted cleanly across restart' },
      ],
    }

    // Arm the between-batch barrier, start GC, wait until batch 1 has committed,
    // then run normal save operations and prove they complete while GC is still in flight.
    const holdPath = path.join(srv.cwd, 'chunk-gc-hold')
    const enteredPath = path.join(srv.cwd, 'chunk-gc-entered')
    const releasePath = path.join(srv.cwd, 'chunk-gc-release')
    await writeFile(holdPath, '')

    let gcDone = false
    const gcPromise = client.fetch('/api/db/chunks/purge-orphans', { method: 'POST' })
      .finally(() => { gcDone = true })

    await waitForFile(enteredPath)
    expect(gcDone).toBe(false)

    const patchRes = await client.fetch('/api/patch', {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'file-path': DB_BLOB_HEX },
      body: JSON.stringify({
        patch: [{ op: 'replace', path: '/characters/0/desc', value: 'patched-during-gc' }],
        expectedHash: initial.hash,
      }),
    })
    expect(patchRes.status).toBe(200)
    expect(gcDone).toBe(false)

    const chatRes = await client.fetch(`/api/chat-content/${encodeURIComponent(targetChar.chaId)}/0`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        'x-chat-id': targetChat.id,
      },
      body: JSON.stringify(patchedChat),
    })
    expect(chatRes.status).toBe(200)
    expect(gcDone).toBe(false)

    await flushDb(client, sessionCookie)
    expect(gcDone).toBe(false)

    // Release the barrier so GC finishes remaining batches.
    await writeFile(releasePath, '')
    const gcRes = await gcPromise
    expect(gcRes.status).toBe(200)
    const gcBody = await gcRes.json() as any
    expect(gcBody.ok).toBe(true)
    expect(gcBody.deleted).toBeGreaterThan(0)

    // Restart the server against the same save directory to prove durability.
    await stopChild(srv.child)
    const restarted = await startServerOnExistingDir(srv.cwd, { POCKETRISU_CHUNK_GC_BATCH_SIZE: '1' })
    const clientAfter = await createClient(restarted.port, srv.password)

    const persisted = await readDb(clientAfter)
    expect(persisted.db.characters[0].desc).toBe('patched-during-gc')

    const chatRead = await clientAfter.fetch(
      `/api/chat-content/${encodeURIComponent(targetChar.chaId)}/0?chatId=${encodeURIComponent(targetChat.id)}`,
    )
    expect(chatRead.status).toBe(200)
    const chatObj = decodeRisuDat(Buffer.from(await chatRead.arrayBuffer())) as any
    expect(chatObj.note).toBe('concurrent-note')
    expect(chatObj.message.some((m: any) => m.data === 'reply persisted cleanly across restart')).toBe(true)
  })

  test('enforces mutual exclusion (409 DB_MAINTENANCE_BUSY) for overlapping GC and Optimize', async () => {
    const { client, srv } = await boot({
      POCKETRISU_CHUNK_GC_BATCH_SIZE: '1',
      NODE_OPTIONS: `--require ${CHUNK_GC_PRELOAD}`,
    })

    for (let i = 10; i < 15; i++) {
      expect((await uploadZip(client, denseDbBlob(i))).status).toBe(200)
    }

    const holdPath = path.join(srv.cwd, 'chunk-gc-hold')
    const enteredPath = path.join(srv.cwd, 'chunk-gc-entered')
    const releasePath = path.join(srv.cwd, 'chunk-gc-release')
    await writeFile(holdPath, '')

    // Hold GC mid-run and deterministically verify both overlapping GC and Optimize get 409.
    let gcDone = false
    const gcPromise = client.fetch('/api/db/chunks/purge-orphans', { method: 'POST' })
      .finally(() => { gcDone = true })
    await waitForFile(enteredPath)
    expect(gcDone).toBe(false)

    const overlapGc = await client.fetch('/api/db/chunks/purge-orphans', { method: 'POST' })
    expect(overlapGc.status).toBe(409)
    expect((await overlapGc.json() as any).code).toBe('DB_MAINTENANCE_BUSY')

    const overlapOpt = await client.fetch('/api/db/optimize', { method: 'POST' })
    expect(overlapOpt.status).toBe(409)
    expect((await overlapOpt.json() as any).code).toBe('DB_MAINTENANCE_BUSY')

    await writeFile(releasePath, '')
    const gcRes = await gcPromise
    expect(gcRes.status).toBe(200)

    // Lock is released cleanly after completion.
    await unlink(enteredPath).catch(() => {})
    await unlink(releasePath).catch(() => {})
    const followUp = await client.fetch('/api/db/chunks/purge-orphans', { method: 'POST' })
    expect(followUp.status).toBe(200)
  })

  test('post-GC snapshot restore and deactivated character reactivation preserve all messages and assets', async () => {
    const { client } = await boot({ POCKETRISU_BACKUP_INTERVAL_MS: '0' })
    const sessionCookie = await acquireSessionCookie(client)

    // 1. Import chunked DB with two characters + assets.
    expect((await client.importBackup(buildArchiveAndSnapshotBackup('S1'))).ok).toBe(true)

    // 2. Deactivate arch-gc (writes chunked archive/* payload and moves stub via /api/patch).
    const archRes = await client.fetch('/api/characters/arch-gc/archive', { method: 'POST' })
    expect(archRes.status).toBe(200)
    const { stub } = await archRes.json() as any
    expect(stub.bytes).toBeGreaterThan(4096)

    const beforeArchivePatch = await readDb(client)
    const archIdx = beforeArchivePatch.db.characters.findIndex((c: any) => c.chaId === 'arch-gc')
    const moveRes = await client.fetch('/api/patch', {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'file-path': DB_BLOB_HEX },
      body: JSON.stringify({
        patch: [
          { op: 'remove', path: `/characters/${archIdx}` },
          { op: 'add', path: '/nodeOnlyArchivedCharacters', value: [stub] },
        ],
        expectedHash: beforeArchivePatch.hash,
      }),
    })
    expect(moveRes.status).toBe(200)
    await flushDb(client, sessionCookie)

    // 3. Lower snapshot count limit to 1 and perform two distinct large edits + flushes so
    //    earlier snapshots rotate out (creating real orphan chunks) while the newest snapshot stays.
    const limitsInfo = await (await client.fetch('/api/db/snapshots/limits')).json() as any
    const putLim = await client.fetch('/api/db/snapshots/limits', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ maxCount: 1, maxBytes: limitsInfo.bounds.maxBytes }),
    })
    expect(putLim.status).toBe(200)

    for (const marker of ['SNAP-REV-A', 'SNAP-REV-B']) {
      const cur = await readDb(client)
      const pRes = await client.fetch('/api/patch', {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'file-path': DB_BLOB_HEX },
        body: JSON.stringify({
          patch: [
            { op: 'replace', path: '/characters/0/desc', value: `${marker}-` + 'delta '.repeat(2000) },
          ],
          expectedHash: cur.hash,
        }),
      })
      expect(pRes.status).toBe(200)
      await flushDb(client, sessionCookie)
    }

    const preGcStats = await getStats(client)
    expect(preGcStats.chunks.orphanBytes).toBeGreaterThan(0)
    expect(preGcStats.backups.kv.count).toBe(1)

    // 4. Run manual chunk GC.
    const gcRes = await client.fetch('/api/db/chunks/purge-orphans', { method: 'POST' })
    expect(gcRes.status).toBe(200)
    const gcBody = await gcRes.json() as any
    expect(gcBody.deleted).toBeGreaterThan(0)
    expect((await getStats(client)).chunks.orphanBytes).toBe(0)

    // 5. Reactivate deactivated character arch-gc after GC -> messages & assets intact.
    const actRes = await client.fetch('/api/characters/arch-gc/activate', { method: 'POST' })
    expect(actRes.status).toBe(200)
    const { character: reactivated } = await actRes.json() as any
    expect(reactivated.chaId).toBe('arch-gc')
    expect(reactivated.chats).toHaveLength(1)

    const preReactivate = await readDb(client)
    const reactivatePatch = await client.fetch('/api/patch', {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'file-path': DB_BLOB_HEX },
      body: JSON.stringify({
        patch: [
          { op: 'add', path: '/characters/-', value: reactivated },
          { op: 'replace', path: '/nodeOnlyArchivedCharacters', value: [] },
        ],
        expectedHash: preReactivate.hash,
      }),
    })
    expect(reactivatePatch.status).toBe(200)

    const exportedAfterReactivate = decodeRisuDat(dbBlobFromExport(await client.exportBackup())) as any
    const archAfter = exportedAfterReactivate.characters.find((c: any) => c.chaId === 'arch-gc')
    expect(archAfter).toBeTruthy()
    expect(archAfter.chats[0].message).toHaveLength(80)
    expect(archAfter.chats[0].message[0].data).toContain('ARCH msg 0 S1')

    const archAsset = await client.fetch('/api/read', { headers: { 'file-path': hex('assets/arch-gc.png') } })
    expect(archAsset.status).toBe(200)
    expect(Buffer.from(await archAsset.arrayBuffer()).toString('utf-8')).toBe('png-bytes-arch-gc')

    // 6. Restore surviving snapshot after GC -> snapshot data intact.
    const snaps = (await (await client.fetch('/api/db/snapshots')).json()).snapshots
    expect(snaps.length).toBeGreaterThan(0)
    const restoreRes = await client.fetch('/api/db/snapshots/restore', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ key: snaps[0].key }),
    })
    expect(restoreRes.status).toBe(200)

    const restoredDb = await readDb(client)
    expect(restoredDb.db.characters.some((c: any) => c.chaId === 'keep-gc')).toBe(true)
    expect(restoredDb.db.characters.find((c: any) => c.chaId === 'keep-gc').desc).toContain('SNAP-REV-')
  })
})
