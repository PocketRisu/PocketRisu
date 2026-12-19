/**
 * Wave 2b compat: /api/request-logs/*, /api/patch `timings` and
 * /api/backup/server/save must answer identically on the Node (server.cjs +
 * request-logs.cjs) and Rust (server/rust) backends.
 *
 * Run against Node with the plain vitest command and against Rust with
 * POCKETRISU_RUST_SERVER=1 (see package completion notes); the backend is
 * chosen by helpers/spawnServer.ts.
 */
import { describe, test, expect, beforeAll, afterAll } from 'vitest'
import path from 'node:path'
import { realpathSync } from 'node:fs'
import { mkdir, readFile } from 'node:fs/promises'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'
import { createSeedBackup } from './helpers/seed.js'
import { decodeBackup } from './helpers/decode.js'

const utils = require('../../server/node/utils.cjs') as typeof import('../../server/node/utils.cjs')

const DB_KEY_HEX = Buffer.from('database/database.bin').toString('hex')

let srv: ServerHandle
let client: RisuClient

beforeAll(async () => {
  srv = await spawnServer()
  client = await createClient(srv.port, srv.password)
  const imported = await client.importBackup(createSeedBackup({ characterCount: 2, chatsPerCharacter: 1, messagesPerChat: 2, includeAssets: true }))
  expect(imported.ok).toBe(true)
})
afterAll(async () => { await srv?.cleanup() })

interface Frame { type: string; [key: string]: unknown }

function parseNdjson(text: string): Frame[] {
  return text.split('\n').filter(line => line.trim()).map(line => JSON.parse(line) as Frame)
}

describe('/api/request-logs parity', () => {
  test('stats, usage shape, URL filters and staged deletes match the node contract', async () => {
    const now = Date.now()
    const entries = [
      { timestamp: now - 5000, category: 'llm', source: 'main', model: 'alpha', provider: 'openai', url: 'https://api.test/v1/chat', chatId: 'c1', success: true, durationMs: 120, inputTokens: 10, outputTokens: 5, requestBody: 'hello', responseBody: 'world' },
      { timestamp: now - 4000, category: 'tts', model: 'vox', url: 'https://tts.test/say', success: false, durationMs: 80, errorMessage: 'boom', requestBody: 'x' },
      { timestamp: now - 3000, category: 'llm', source: 'sub', model: 'beta', provider: 'anthropic', url: 'https://api.test/v2/chat', chatId: 'c2', success: true, durationMs: 200, inputTokens: 7, outputTokens: 3 },
    ]
    const posted = await (await client.fetch('/api/request-logs', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(entries),
    })).json() as Record<string, unknown>
    expect(posted).toMatchObject({ success: true, written: 3 })

    // The storage gauge reads flat keys — the old nested shape rendered NaN GB.
    const stats = await (await client.fetch('/api/request-logs/stats')).json() as Record<string, number & boolean>
    expect(stats.success).toBe(true)
    expect(stats.requestCount).toBe(3)
    expect(stats.requestBytes).toBeGreaterThan(0)
    // Statistics are token-shaped: request-logs.cjs only admits llm rows.
    expect(stats.usageCount).toBe(2)
    expect(stats.maxTotalBytes).toBe(256 * 1024 * 1024)
    expect(stats.maxPluginBytes).toBe(32 * 1024 * 1024)

    const usage = await (await client.fetch('/api/request-logs/usage')).json() as Record<string, any>
    expect(usage.success).toBe(true)
    expect(usage.total.requests).toBe(2)
    expect(usage.total.failed).toBe(0)
    expect(usage.byDay).toBeUndefined()
    expect(Array.isArray(usage.daily)).toBe(true)
    const days = usage.daily.map((d: { day: string }) => d.day)
    expect(days).toEqual([...days].sort())
    expect(usage.daily.length).toBeGreaterThan(0)
    for (const item of usage.byModel) {
      expect(item).toHaveProperty('provider')
    }
    // ORDER BY (SUM(input)+SUM(output)) DESC — alpha (15 tokens) leads beta (10).
    expect(usage.byModel[0].model).toBe('alpha')
    expect(usage.bySource.map((s: { source: string }) => s.source)).toContain('main')
    // Dimensions are the DISTINCT values in the usage table, not a fixed list.
    expect(usage.dimensions.models).toEqual(['alpha', 'beta'])
    expect(usage.dimensions.categories).toEqual(['llm'])

    // URL-form filter params (strings) must bind exactly like Node's query.
    const filtered = await (await client.fetch(`/api/request-logs/usage?success=1&categories=llm&since=${now - 6000}`)).json() as Record<string, any>
    expect(filtered.total.requests).toBe(2)
    expect(filtered.total.failed).toBe(0)
    const failedOnly = await (await client.fetch('/api/request-logs?failed=1')).json() as Record<string, any>
    expect(failedOnly.total).toBe(1)
    const chatOnly = await (await client.fetch('/api/request-logs?chat_id=c1&success=1')).json() as Record<string, any>
    expect(chatOnly.content).toHaveLength(1)

    // DELETE clears bodies but keeps statistics unless ?usage=1.
    const delRes = await client.fetch('/api/request-logs', { method: 'DELETE' })
    expect((await delRes.json())).toMatchObject({ success: true })
    const afterBodies = await (await client.fetch('/api/request-logs/stats')).json() as Record<string, number>
    expect(afterBodies.requestCount).toBe(0)
    expect(afterBodies.usageCount).toBe(2)
    await client.fetch('/api/request-logs?usage=1', { method: 'DELETE' })
    const afterUsage = await (await client.fetch('/api/request-logs/stats')).json() as Record<string, number>
    expect(afterUsage.usageCount).toBe(0)
  })
})

describe('/api/patch timings parity', () => {
  async function readHash(): Promise<string> {
    const res = await client.fetch('/api/read', { headers: { 'file-path': DB_KEY_HEX } })
    expect(res.status).toBe(200)
    const db = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await res.arrayBuffer())))
    return utils.calculateHash(db).toString(16)
  }

  function sendPatch(patch: unknown[], expectedHash: string) {
    return client.fetch('/api/patch', {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'file-path': DB_KEY_HEX },
      body: JSON.stringify({ patch, expectedHash }),
    })
  }

  test('successful patches report numeric stage timings and lastPersistMs after a flush', async () => {
    const first = await sendPatch([{ op: 'add', path: '/compatTimingsProbe', value: 1 }], await readHash())
    expect(first.status).toBe(200)
    const body = await first.json() as { success: boolean; timings?: Record<string, number> }
    expect(body.success).toBe(true)
    for (const key of ['queueMs', 'hashMs', 'applyMs', 'etagMs', 'totalMs']) {
      expect(typeof body.timings?.[key], `timings.${key}`).toBe('number')
      expect(body.timings?.[key]).toBeGreaterThanOrEqual(0)
    }

    // A flushed debounced persist feeds the following response's lastPersistMs.
    // /api/db/flush authenticates via the session cookie on Node
    // (sessionAuthMiddleware); POST /api/session mints it on both backends.
    const sessionRes = await client.fetch('/api/session', { method: 'POST' })
    expect(sessionRes.status).toBe(200)
    const cookie = sessionRes.headers.getSetCookie?.()[0]?.split(';')[0] ?? sessionRes.headers.get('set-cookie')?.split(';')[0] ?? ''
    expect(cookie).toContain('risu-session=')
    const flush = await client.fetch('/api/db/flush', { method: 'POST', headers: { cookie } })
    expect(flush.status).toBe(200)
    expect((await flush.json())).toMatchObject({ success: true })
    const second = await sendPatch([{ op: 'replace', path: '/compatTimingsProbe', value: 2 }], await readHash())
    expect(second.status).toBe(200)
    const secondBody = await second.json() as { timings?: Record<string, number> }
    expect(typeof secondBody.timings?.lastPersistMs).toBe('number')
    expect(secondBody.timings!.lastPersistMs).toBeGreaterThanOrEqual(0)
  })
})

describe('/api/backup/server/save parity', () => {
  test('streams progress + done frames and writes a reassembled backup into the configured dir', async () => {
    const rawBackupDir = path.join(srv.cwd, 'data', 'compat-server-backup')
    await mkdir(rawBackupDir, { recursive: true })
    const backupDir = realpathSync(rawBackupDir)
    const putPath = await client.fetch('/api/backup/server/path', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ path: backupDir }),
    })
    expect(putPath.status).toBe(200)

    const res = await client.fetch('/api/backup/server/save', { method: 'POST' })
    expect(res.status).toBe(200)
    expect(res.headers.get('content-type')).toContain('ndjson')
    const frames = parseNdjson(await res.text())
    const progress = frames.filter(f => f.type === 'progress')
    expect(progress.length).toBeGreaterThan(0)
    const lastProgress = progress[progress.length - 1]
    expect(lastProgress.current).toBe(lastProgress.total)
    expect(Number(lastProgress.bytes)).toBeGreaterThan(0)
    expect(Number(lastProgress.totalBytes)).toBeGreaterThan(0)

    const done = frames.find(f => f.type === 'done')
    expect(done, `done frame missing in ${JSON.stringify(frames)}`).toBeTruthy()
    expect(done!.ok).toBe(true)
    expect(done!.dir).toBe(backupDir)
    const filename = String(done!.filename)
    expect(filename).toMatch(/^risu-backup-\d+\.bin$/)
    expect(Number(done!.size)).toBeGreaterThan(0)

    const written = await readFile(path.join(backupDir, filename))
    expect(written.length).toBe(Number(done!.size))

    const entries = decodeBackup(written)
    const names = entries.map(e => e.name)
    expect(names).toContain('database.risudat')
    // Seed assets were imported under assets/<hex> and ship by basename.
    expect(names).toContain(Buffer.from('test-asset-0').toString('hex'))
    // The database entry must be the full reassembly, chat bodies included.
    const db = await utils.decodeRisuSave(entries.find(e => e.name === 'database.risudat')!.data) as any
    expect(db.characters.length).toBe(2)
    for (const character of db.characters) {
      expect(character.chats[0].message.length).toBe(2)
    }
  })
})
