import { describe, it, expect, afterEach } from 'vitest'
import { spawn, execFileSync, type ChildProcess } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs/promises'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'

const utils = require('./utils.cjs') as typeof import('./utils.cjs')
const SERVER_PATH = path.resolve(__dirname, 'server.cjs')
const LOGS_PATH = path.resolve(__dirname, 'logs.cjs')
const DB_PATH = path.resolve(__dirname, 'db.cjs')
const TEST_PASSWORD = 'sec-hardening-pass'

function hex(key: string): string {
  return Buffer.from(key, 'utf8').toString('hex')
}

async function reservePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const srv = net.createServer()
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address()
      if (addr && typeof addr === 'object') {
        const port = addr.port
        srv.close(() => resolve(port))
      } else {
        srv.close(() => reject(new Error('Failed to reserve port')))
      }
    })
    srv.on('error', reject)
  })
}

function signJwt(secret: string): string {
  const now = Math.floor(Date.now() / 1000)
  const header = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
  const payload = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
  const sig = crypto.createHmac('sha256', secret).update(`${header}.${payload}`).digest('base64url')
  return `${header}.${payload}.${sig}`
}

interface StartedServer {
  port: number
  tempDir: string
  jwt: string
  sessionCookie: string
  baseUrl: string
  stop: () => Promise<void>
}

const cleanups: Array<() => Promise<void>> = []

afterEach(async () => {
  while (cleanups.length > 0) {
    const fn = cleanups.pop()!
    await fn().catch(() => {})
  }
})

async function startServer(): Promise<StartedServer> {
  const tempDir = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-sec-'))
  await fs.mkdir(path.join(tempDir, 'save'), { recursive: true })
  await fs.mkdir(path.join(tempDir, 'backups'), { recursive: true })
  await fs.writeFile(path.join(tempDir, 'save', '__password'), TEST_PASSWORD, 'utf8')

  const port = await reservePort()
  const child: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
    cwd: tempDir,
    env: {
      ...process.env,
      PORT: String(port),
      NODE_ENV: 'test',
      RISU_TUNNEL_DISABLED: 'true',
      RISU_UPDATE_CHECK: 'false',
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  })

  let exited = false
  let stderrBuf = ''
  child.stderr?.on('data', (chunk: Buffer) => { stderrBuf += chunk.toString() })
  child.once('exit', () => { exited = true })

  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
    child.stdout?.on('data', (chunk: Buffer) => {
      if (chunk.toString().includes('server is running')) {
        clearTimeout(timer)
        resolve()
      }
    })
    child.once('error', (err) => { clearTimeout(timer); reject(err) })
    child.once('exit', (code) => {
      clearTimeout(timer)
      reject(new Error(`Server exited early with ${code}: ${stderrBuf}`))
    })
  })

  const jwtSecret = (await fs.readFile(path.join(tempDir, 'save', '__jwt_secret'), 'utf8')).trim()
  const jwt = signJwt(jwtSecret)
  const baseUrl = `http://127.0.0.1:${port}`

  const sessRes = await fetch(`${baseUrl}/api/session`, {
    method: 'POST',
    headers: { 'risu-auth': jwt, 'x-session-id': 'test-boot-session' },
  })
  expect(sessRes.status).toBe(200)
  const setCookie = sessRes.headers.get('set-cookie') ?? ''
  const match = setCookie.match(/(risu-session=[^;]+)/)
  const sessionCookie = match ? match[1] : ''

  const stop = async () => {
    if (!exited) {
      child.kill('SIGTERM')
      await new Promise<void>((resolve) => {
        const t = setTimeout(() => {
          try { child.kill('SIGKILL') } catch {}
          resolve()
        }, 3000)
        child.once('exit', () => { clearTimeout(t); resolve() })
      })
    }
    await fs.rm(tempDir, { recursive: true, force: true })
  }

  cleanups.push(stop)
  return { port, tempDir, jwt, sessionCookie, baseUrl, stop }
}

describe('security and durability hardening regressions', () => {
  it('enforces the public body limit before dispatching a JSON request', async () => {
    const { baseUrl } = await startServer()
    const response = await fetch(`${baseUrl}/api/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ password: 'fixture', padding: 'x'.repeat(1024 * 1024) }),
    })
    expect(response.status).toBe(413)
    await response.text()
  })

  it('returns 400 on non-string POST /api/login password without crashing', async () => {
    const srv = await startServer()
    const badRes = await fetch(`${srv.baseUrl}/api/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ password: 123 }),
    })
    expect(badRes.status).toBe(400)

    const goodRes = await fetch(`${srv.baseUrl}/api/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ password: TEST_PASSWORD }),
    })
    expect(goodRes.status).toBe(200)
  })

  it('rejects malformed or non-http risu-url on /proxy2 and strips risu-auth and cookie when forwarding', async () => {
    const srv = await startServer()

    const malformed = await fetch(`${srv.baseUrl}/proxy2`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'risu-url': '%E0%A4%A' },
    })
    expect(malformed.status).toBe(400)

    const nonHttp = await fetch(`${srv.baseUrl}/proxy2`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'risu-url': encodeURIComponent('data:text/plain,hello') },
    })
    expect(nonHttp.status).toBe(400)

    for (const target of [
      'http://[::ffff:100.100.100.200]/',
      `http://[::ffff:127.0.0.1]:${srv.port}/api/read`,
    ]) {
      const blocked = await fetch(`${srv.baseUrl}/proxy2`, {
        method: 'POST',
        headers: { 'risu-auth': srv.jwt, 'risu-url': encodeURIComponent(target) },
      })
      expect(blocked.status, target).toBe(400)
    }

    let receivedHeaders: http.IncomingHttpHeaders = {}
    const echoSrv = http.createServer((req, res) => {
      receivedHeaders = req.headers
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true }))
    })
    await new Promise<void>((resolve) => echoSrv.listen(0, '127.0.0.1', resolve))
    cleanups.push(() => new Promise<void>((resolve) => echoSrv.close(() => resolve())))
    const echoAddr = echoSrv.address() as net.AddressInfo

    const blockedLocal = await fetch(`${srv.baseUrl}/proxy2`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'risu-url': encodeURIComponent(`http://127.0.0.1:${echoAddr.port}/echo`),
      },
      body: 'ping',
    })
    expect(blockedLocal.status).toBe(400)

    const enableLocalDb = await fetch(`${srv.baseUrl}/api/write`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'cookie': srv.sessionCookie,
        'file-path': hex('database/database.bin'),
        'content-type': 'application/octet-stream',
      },
      body: Buffer.from(utils.encodeRisuSaveLegacy({
        characters: [],
        localNetworkMode: true,
        forceReplaceUrl: `http://127.0.0.1:${echoAddr.port}/echo`,
      })),
    })
    expect(enableLocalDb.status).toBe(200)

    const proxied = await fetch(`${srv.baseUrl}/proxy2`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'cookie': 'secret=leak-me; risu-session=leak-session',
        'risu-url': encodeURIComponent(`http://127.0.0.1:${echoAddr.port}/echo`),
      },
      body: 'ping',
    })
    expect(proxied.status).toBe(200)
    expect(receivedHeaders['risu-auth']).toBeUndefined()
    expect(receivedHeaders['cookie']).toBeUndefined()
  })

  it('blocks non-asset keys on /api/asset/:hexKey and sets hardened headers on allowed assets', async () => {
    const srv = await startServer()

    const forbidden = await fetch(`${srv.baseUrl}/api/asset/${hex('database/database.bin')}`, {
      headers: { 'risu-auth': srv.jwt, 'cookie': srv.sessionCookie },
    })
    expect(forbidden.status).toBe(403)

    const writeRes = await fetch(`${srv.baseUrl}/api/write`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'cookie': srv.sessionCookie,
        'file-path': hex('assets/hello.txt'),
        'content-type': 'application/octet-stream',
      },
      body: Buffer.from('hello-asset'),
    })
    expect(writeRes.status).toBe(200)

    const assetRes = await fetch(`${srv.baseUrl}/api/asset/${hex('assets/hello.txt')}`, {
      headers: { 'risu-auth': srv.jwt, 'cookie': srv.sessionCookie },
    })
    expect(assetRes.status).toBe(200)
    const cacheControl = assetRes.headers.get('cache-control') ?? ''
    expect(cacheControl).toContain('private')
    expect(cacheControl).not.toContain('public')
    expect(assetRes.headers.get('x-content-type-options')).toBe('nosniff')
    const csp = assetRes.headers.get('content-security-policy') ?? ''
    expect(csp).toContain("default-src 'none'")
    expect(csp).toContain('sandbox')
    expect(await assetRes.text()).toBe('hello-asset')
  })

  it('masks query-param secrets and x-goog-api-key headers in logs.cjs:maskSensitive', async () => {
    const tempDir = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-logs-'))
    await fs.mkdir(path.join(tempDir, 'save'), { recursive: true })
    cleanups.push(() => fs.rm(tempDir, { recursive: true, force: true }))

    const script = `
      const { maskSensitive } = require(${JSON.stringify(LOGS_PATH)});
      const maskedUrl = maskSensitive('https://api.example.com/v1?key=AIzaSecret123&token=tok_secret_456&safe=1');
      const maskedHeader = maskSensitive('x-goog-api-key: AIzaGoogSecret999');
      process.stdout.write(JSON.stringify({ maskedUrl, maskedHeader }));
    `
    const out = execFileSync(process.execPath, ['-e', script], { cwd: tempDir, encoding: 'utf8' })
    const parsed = JSON.parse(out) as { maskedUrl: string; maskedHeader: string }
    expect(parsed.maskedUrl).not.toContain('AIzaSecret123')
    expect(parsed.maskedUrl).not.toContain('tok_secret_456')
    expect(parsed.maskedUrl).toContain('safe=1')
    expect(parsed.maskedHeader).not.toContain('AIzaGoogSecret999')
  })

  it('preserves unpersisted dbCache state when a subsequent /api/patch fails', async () => {
    const srv = await startServer()
    const dbKey = hex('database/database.bin')
    const initialDb = { characters: [{ chaId: 'c1', name: 'initial', chats: [] }] }

    const initRes = await fetch(`${srv.baseUrl}/api/write`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'cookie': srv.sessionCookie,
        'file-path': dbKey,
        'content-type': 'application/octet-stream',
      },
      body: Buffer.from(utils.encodeRisuSaveLegacy(initialDb)),
    })
    expect(initRes.status).toBe(200)

    const read0 = await fetch(`${srv.baseUrl}/api/read`, {
      headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
    })
    expect(read0.status).toBe(200)
    const db0 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await read0.arrayBuffer()))) as any
    const h0 = utils.calculateHash(db0).toString(16)

    const okPatch = await fetch(`${srv.baseUrl}/api/patch`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json', 'file-path': dbKey },
      body: JSON.stringify({
        patch: [{ op: 'replace', path: '/characters/0/name', value: 'unpersisted-v1' }],
        expectedHash: h0,
      }),
    })
    expect(okPatch.status).toBe(200)

    db0.characters[0].name = 'unpersisted-v1'
    const h1 = utils.calculateHash(db0).toString(16)

    const badPatch = await fetch(`${srv.baseUrl}/api/patch`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json', 'file-path': dbKey },
      body: JSON.stringify({
        patch: [
          { op: 'replace', path: '/characters/0/name', value: 'should-rollback' },
          { op: 'replace', path: '/characters/99/name', value: 'missing' },
        ],
        expectedHash: h1,
      }),
    })
    expect(badPatch.status).toBe(500)

    const readAfter = await fetch(`${srv.baseUrl}/api/read`, {
      headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
    })
    expect(readAfter.status).toBe(200)
    const dbAfter = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readAfter.arrayBuffer()))) as any
    expect(dbAfter.characters[0].name).toBe('unpersisted-v1')
  })

  it('does not overwrite existing database/database.bin in kv and ignores hex directories in db.cjs:migrateFromSaveDir', async () => {
    const tempDir = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-dbmig-'))
    const saveDir = path.join(tempDir, 'save')
    await fs.mkdir(saveDir, { recursive: true })
    cleanups.push(() => fs.rm(tempDir, { recursive: true, force: true }))

    execFileSync(
      process.execPath,
      [
        '-e',
        `
          const db = require(${JSON.stringify(DB_PATH)});
          db.kvSet('database/database.bin', Buffer.from('existing-kv-db'));
          db.db.close();
        `,
      ],
      { cwd: tempDir, encoding: 'utf8' },
    )

    await fs.writeFile(path.join(saveDir, hex('database/database.bin')), Buffer.from('stale-save-file'))
    await fs.mkdir(path.join(saveDir, hex('assets/dir_key.bin')), { recursive: true })
    await fs.writeFile(path.join(saveDir, hex('assets/dir_key.bin'), 'nested.txt'), 'ignored')
    await fs.writeFile(path.join(saveDir, hex('assets/migrated.txt')), Buffer.from('migrated-ok'))

    const checkOut = execFileSync(
      process.execPath,
      [
        '-e',
        `
          const db = require(${JSON.stringify(DB_PATH)});
          const dbVal = db.kvGet('database/database.bin')?.toString('utf8') ?? null;
          const migVal = db.kvGet('assets/migrated.txt')?.toString('utf8') ?? null;
          const dirVal = db.kvGet('assets/dir_key.bin');
          db.db.close();
          process.stdout.write('\\nRESULT:' + JSON.stringify({ dbVal, migVal, dirVal }) + '\\n');
        `,
      ],
      { cwd: tempDir, encoding: 'utf8' },
    )
    const resultLine = checkOut.split(/\r?\n/).find((line) => line.startsWith('RESULT:'))
    expect(resultLine).toBeDefined()
    const res = JSON.parse(resultLine!.slice('RESULT:'.length)) as { dbVal: string | null; migVal: string | null; dirVal: unknown }
    expect(res.dbVal).toBe('existing-kv-db')
    expect(res.migVal).toBe('migrated-ok')
    expect(res.dirVal).toBeNull()
  })

  it('releases sessionLock when an NDJSON /api/backup/import request aborts or fails early', async () => {
    const srv = await startServer()

    await new Promise<void>((resolve) => {
      const req = http.request({
        hostname: '127.0.0.1',
        port: srv.port,
        path: '/api/backup/import',
        method: 'POST',
        headers: {
          'risu-auth': srv.jwt,
          'x-session-id': 'abort-session-1',
          'content-type': 'application/x-ndjson',
        },
      }, (res) => {
        res.resume()
        res.once('end', resolve)
        res.once('close', resolve)
      })
      req.on('error', () => resolve())
      req.write('{"invalid-ndjson-without-newline')
      setTimeout(() => {
        req.destroy()
        resolve()
      }, 50)
    })

    const controller = new AbortController()
    const timer = setTimeout(() => controller.abort(), 3000)
    try {
      const nextSess = await fetch(`${srv.baseUrl}/api/session`, {
        method: 'POST',
        headers: { 'risu-auth': srv.jwt, 'x-session-id': 'follow-up-session' },
        signal: controller.signal,
      })
      expect(nextSess.status).toBe(200)
    } finally {
      clearTimeout(timer)
    }
  })

  it('serves 304 for matching db ETag, reuses valid session cookie, and rejects cross-origin db flush', async () => {
    const srv = await startServer()
    const dbKey = hex('database/database.bin')
    const initialDb = {
      characters: [{ chaId: 'c1', name: 'One', chats: [], customscript: [], triggerscript: [] }],
      modules: [],
      personas: [],
    }

    const writeRes = await fetch(`${srv.baseUrl}/api/write`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'cookie': srv.sessionCookie,
        'file-path': dbKey,
        'content-type': 'application/octet-stream',
      },
      body: Buffer.from(utils.encodeRisuSaveLegacy(initialDb)),
    })
    expect(writeRes.status).toBe(200)
    const writeJson = await writeRes.json() as { etag: string }
    expect(typeof writeJson.etag).toBe('string')

    const read1 = await fetch(`${srv.baseUrl}/api/read`, {
      headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
    })
    expect(read1.status).toBe(200)
    const etag1 = read1.headers.get('x-db-etag')
    expect(etag1).toBe(writeJson.etag)

    const read304 = await fetch(`${srv.baseUrl}/api/read`, {
      headers: { 'risu-auth': srv.jwt, 'file-path': dbKey, 'if-none-match': etag1! },
    })
    expect(read304.status).toBe(304)

    // Existing valid session cookie is reused instead of rotated on /api/session
    const sessRes = await fetch(`${srv.baseUrl}/api/session`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'cookie': srv.sessionCookie },
    })
    expect(sessRes.status).toBe(200)
    const setCookieHeader = sessRes.headers.get('set-cookie') || ''
    const originalToken = srv.sessionCookie.split('risu-session=')[1]?.split(';')[0]
    expect(setCookieHeader).toContain(`risu-session=${originalToken}`)

    // Cross-origin POST /api/db/flush rejected with 403
    const evilFlush = await fetch(`${srv.baseUrl}/api/db/flush`, {
      method: 'POST',
      headers: {
        'cookie': srv.sessionCookie,
        'origin': 'https://evil.example',
        'sec-fetch-site': 'cross-site',
      },
    })
    expect(evilFlush.status).toBe(403)
  })

  it('serves unauthenticated /healthz liveness probe with no-store', async () => {
    const srv = await startServer()
    const res = await fetch(`${srv.baseUrl}/healthz`)
    expect(res.status).toBe(200)
    expect(res.headers.get('cache-control') || '').toContain('no-store')
    expect(await res.json()).toEqual({ status: 'ok' })
  })
})
