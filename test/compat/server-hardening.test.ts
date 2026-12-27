/**
 * Server hardening regressions verified against a real spawned server:
 * - non-string /api/login password returns 400 and never crashes the server
 * - /api/asset/:hexKey blocks non-asset KV keys and serves private cache headers
 * - /api/token/refresh rejects malformed JWTs without crashing
 */
import { afterAll, beforeAll, describe, expect, test } from 'vitest'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient, type RisuClient } from './helpers/client.js'
import { createSeedBackup } from './helpers/seed.js'

const DB_KEY_HEX = Buffer.from('database/database.bin', 'utf-8').toString('hex')
const hex = (s: string) => Buffer.from(s, 'utf-8').toString('hex')

let srv: ServerHandle
let client: RisuClient
let sessionCookie = ''

beforeAll(async () => {
  srv = await spawnServer()
  client = await createClient(srv.port, srv.password)
  expect((await client.importBackup(createSeedBackup({ characterCount: 1, messagesPerChat: 1 }))).ok).toBe(true)
  const session = await client.fetch('/api/session', { method: 'POST' })
  sessionCookie = session.headers.get('set-cookie')!.split(';')[0]
})

afterAll(async () => {
  await srv?.cleanup()
})

describe('server hardening', () => {
  test('POST /api/login rejects non-string passwords with 400 and stays alive', async () => {
    const base = `http://127.0.0.1:${srv.port}`
    const bad = await fetch(`${base}/api/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ password: 123 }),
    })
    expect(bad.status).toBe(400)

    const ok = await fetch(`${base}/api/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ password: srv.password }),
    })
    expect(ok.status).toBe(200)
  })

  test('GET /api/asset/:hexKey denies non-asset keys and sets private Cache-Control', async () => {
    const denied = await client.fetch(`/api/asset/${DB_KEY_HEX}`, { headers: { cookie: sessionCookie } })
    expect([403, 404]).toContain(denied.status)

    const assetKey = 'assets/hardening-test.txt'
    const writeRes = await client.fetch('/api/write', {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream', 'file-path': hex(assetKey) },
      body: new Uint8Array(Buffer.from('hello-asset')),
    })
    expect(writeRes.status).toBe(200)

    const assetRes = await client.fetch(`/api/asset/${hex(assetKey)}`, { headers: { cookie: sessionCookie } })
    expect(assetRes.status).toBe(200)
    expect(assetRes.headers.get('cache-control')).toContain('private')
    expect(assetRes.headers.get('cache-control')).not.toContain('public')
    expect(await assetRes.text()).toBe('hello-asset')
  })

  test('POST /api/token/refresh rejects malformed JWTs cleanly', async () => {
    const base = `http://127.0.0.1:${srv.port}`
    for (const token of ['not-a-jwt', 'a.b.c']) {
      const badRes = await fetch(`${base}/api/token/refresh`, {
        method: 'POST',
        headers: { 'risu-auth': token },
      })
      expect(badRes.status).toBe(400)
    }
  })
})
