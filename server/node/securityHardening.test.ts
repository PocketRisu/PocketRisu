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

async function startServer(envOverrides: Record<string, string> = {}): Promise<StartedServer> {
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
      ...envOverrides,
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

    // Cross-origin and cross-port same-site POST /api/db/flush rejected with 403
    const evilFlush = await fetch(`${srv.baseUrl}/api/db/flush`, {
      method: 'POST',
      headers: {
        'cookie': srv.sessionCookie,
        'origin': 'https://evil.example',
        'sec-fetch-site': 'cross-site',
      },
    })
    expect(evilFlush.status).toBe(403)

    const sameSiteCrossPortFlush = await fetch(`${srv.baseUrl}/api/db/flush`, {
      method: 'POST',
      headers: {
        'cookie': srv.sessionCookie,
        'sec-fetch-site': 'same-site',
      },
    })
    expect(sameSiteCrossPortFlush.status).toBe(403)
  })

  it('serves unauthenticated /healthz liveness probe with no-store', async () => {
    const srv = await startServer()
    const res = await fetch(`${srv.baseUrl}/healthz`)
    expect(res.status).toBe(200)
    expect(res.headers.get('cache-control') || '').toContain('no-store')
    expect(await res.json()).toEqual({ status: 'ok' })
  })

  it('strips X-SERVER-REGISTER on /proxy2 without crashing on parsedTargetUrl', async () => {
    const srv = await startServer()
    await fs.writeFile(path.join(srv.tempDir, 'save', '__authcode'), 'secret-auth-code', 'utf8')

    let receivedHeaders: http.IncomingHttpHeaders = {}
    const echoSrv = http.createServer((req, res) => {
      receivedHeaders = req.headers
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ ok: true }))
    })
    await new Promise<void>((resolve) => echoSrv.listen(0, '127.0.0.1', resolve))
    cleanups.push(() => new Promise<void>((resolve) => echoSrv.close(() => resolve())))
    const echoAddr = echoSrv.address() as net.AddressInfo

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
        forceReplaceUrl: `http://127.0.0.1:${echoAddr.port}/register`,
      })),
    })
    expect(enableLocalDb.status).toBe(200)

    const registerRes = await fetch(`${srv.baseUrl}/proxy2`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'authorization': 'X-SERVER-REGISTER',
        'risu-url': encodeURIComponent(`http://127.0.0.1:${echoAddr.port}/register`),
      },
      body: 'payload',
    })
    expect(registerRes.status).toBe(200)
    expect(receivedHeaders['authorization']).toBeUndefined()
  })

  it('refuses unverified self-update, cloudflared download, and standalone updater execution', async () => {
    const srv = await startServer({ RISU_TUNNEL_DISABLED: 'false', PATH: '' })
    const updateRes = await fetch(`${srv.baseUrl}/api/self-update`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'x-session-id': 'test-boot-session' },
    })
    expect(updateRes.status).toBe(503)

    const tunnelRes = await fetch(`${srv.baseUrl}/api/tunnel/start`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt },
    })
    expect(tunnelRes.status).toBe(503)

    const updaterPath = path.resolve(process.cwd(), 'scripts/updater.cjs')
    expect(() => execFileSync(process.execPath, [updaterPath], { stdio: 'pipe' })).toThrow()
  })

  it('restricts SQLite DB files to 0600 on Unix and redacts risu-auth in logs', async () => {
    const srv = await startServer()
    if (process.platform !== 'win32') {
      for (const name of ['risuai.db', 'logs.db', 'request-logs.db', '__jwt_secret', '__password']) {
        const p = path.join(srv.tempDir, 'save', name)
        const st = await fs.stat(p)
        expect(st.mode & 0o777, `${name} should be 0600`).toBe(0o600)
      }
    }
    const postLog = await fetch(`${srv.baseUrl}/api/logs`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
      body: JSON.stringify([{
        level: 'info',
        origin: 'client',
        message: '{"risu-auth":"secret-json-tok"} risu-auth: secret-hdr-tok ?risu-auth=secret-qry-tok',
      }]),
    })
    expect(postLog.status).toBe(200)
    const getLogs = await fetch(`${srv.baseUrl}/api/logs`, {
      headers: { 'risu-auth': srv.jwt },
    })
    expect(getLogs.status).toBe(200)
    const logsBody = JSON.stringify(await getLogs.json())
    expect(logsBody).not.toContain('secret-json-tok')
    expect(logsBody).not.toContain('secret-hdr-tok')
    expect(logsBody).not.toContain('secret-qry-tok')
  })

  it('blocks RisuSave ROOT constructor/prototype pollution and REMOTE path traversal, and caps WS maxPayload', async () => {
    const encodeBlock = (type: number, name: string, content: string) => {
      const nameBuf = Buffer.from(name, 'utf8')
      const contentBuf = Buffer.from(content, 'utf8')
      const lenBuf = Buffer.alloc(4)
      lenBuf.writeUInt32LE(contentBuf.length, 0)
      return Buffer.concat([Buffer.from([type, 0, nameBuf.length]), nameBuf, lenBuf, contentBuf])
    }
    const payload = Buffer.concat([
      Buffer.from('RISUSAVE\0', 'utf8'),
      encodeBlock(1, 'root', '{"characters":[],"constructor":"bad","prototype":"bad","__proto__":"bad","ok":1}'),
      encodeBlock(6, 'rem', '{"v":1,"type":2,"name":"../escape"}'),
    ])
    let resolverCalled = false
    const decoded = await utils.decodeRisuSave(payload, {
      resolveRemote: async () => {
        resolverCalled = true
        return null
      },
    })
    expect(resolverCalled).toBe(false)
    expect(Object.prototype.hasOwnProperty.call(decoded, 'constructor')).toBe(false)
    expect(Object.prototype.hasOwnProperty.call(decoded, 'prototype')).toBe(false)
    expect((decoded as any).ok).toBe(1)

    // Verify both Node WebSocketServer instances enforce the 64 KiB maxPayload DoS guard.
    const serverSrc = await fs.readFile(path.resolve(process.cwd(), 'server/node/server.cjs'), 'utf8')
    const modelJobsSrc = await fs.readFile(path.resolve(process.cwd(), 'server/node/model-jobs.cjs'), 'utf8')
    expect(serverSrc).toMatch(/new WebSocketServer\(\{\s*noServer:\s*true,\s*maxPayload:\s*64 \* 1024\s*\}\)/)
    expect(modelJobsSrc).toMatch(/new WebSocketServer\(\{\s*noServer:\s*true,\s*maxPayload:\s*64 \* 1024\s*\}\)/)
  })

  it('rejects CRLF, invalid header tokens, and prototype keys in risu-header and normalizeForwardHeaders', () => {
    const cleaned = utils.normalizeForwardHeaders({
      'X-Good': 'ok',
      'X-Crlf': 'bad\r\nX-Evil: 1',
      'X-Null': 'bad\0val',
      'Bad Name': 'nope',
      constructor: 'pollute',
      prototype: 'pollute',
    })
    expect(cleaned).toEqual({ 'X-Good': 'ok' })

    for (const payload of [
      { 'X-Test': 'ok\r\nX-Injected: 1' },
      { 'Bad Name': '1' },
      { 'X-Null': 'a\0b' },
    ]) {
      expect(() =>
        utils.buildReverseProxyHeaders(
          {},
          { risuHeaderRaw: encodeURIComponent(JSON.stringify(payload)) },
        ),
      ).toThrow('Invalid risu-header')
    }
  })

  it('rejects symlink files on server backup download, restore, and delete', async () => {
    if (process.platform === 'win32') return
    const srv = await startServer()
    const outsideFile = path.join(srv.tempDir, 'secret.txt')
    await fs.writeFile(outsideFile, 'secret-data', 'utf8')
    const symName = 'risu-backup-1700000000099.bin'
    await fs.symlink(outsideFile, path.join(srv.tempDir, 'backups', symName))

    const dlRes = await fetch(`${srv.baseUrl}/api/backup/server/download/${symName}`, {
      headers: { 'risu-auth': srv.jwt, cookie: srv.sessionCookie },
    })
    expect(dlRes.status).toBe(404)

    const restoreRes = await fetch(`${srv.baseUrl}/api/backup/server/restore`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        cookie: srv.sessionCookie,
        'x-session-id': 'test-boot-session',
        'content-type': 'application/json',
      },
      body: JSON.stringify({ filename: symName }),
    })
    expect(restoreRes.status).toBe(404)

    const delRes = await fetch(`${srv.baseUrl}/api/backup/server/${symName}`, {
      method: 'DELETE',
      headers: {
        'risu-auth': srv.jwt,
        cookie: srv.sessionCookie,
        'x-session-id': 'test-boot-session',
      },
    })
    expect(delRes.status).toBe(404)
    expect(await fs.readFile(outsideFile, 'utf8')).toBe('secret-data')
  })

  it('enforces same-host browser checks on cookie-backed routes, sets no-store on OAuth/backup, redacts cookies/setupCode, and locks SQLite WAL/SHM to 0600', async () => {
    const srv = await startServer()
    const crossPortHeaders = {
      cookie: srv.sessionCookie,
      'sec-fetch-site': 'same-site',
      origin: 'http://127.0.0.1:65535',
    }

    // Cookie-backed /api/test_auth fallback must reject cross-site / same-site requests.
    const testAuthCross = await fetch(`${srv.baseUrl}/api/test_auth`, {
      headers: crossPortHeaders,
    })
    expect(testAuthCross.status).toBe(200)
    expect((await testAuthCross.json()).status).toBe('incorrect')

    // /api/token/refresh must reject cross-site / same-site requests.
    const refreshCross = await fetch(`${srv.baseUrl}/api/token/refresh`, {
      method: 'POST',
      headers: { ...crossPortHeaders, 'risu-auth': srv.jwt },
    })
    expect(refreshCross.status).toBe(403)

    // /api/asset/:hexKey (sessionAuthMiddleware) must reject cross-site / same-site requests.
    const assetHex = Buffer.from('assets/missing.png', 'utf8').toString('hex')
    const assetCross = await fetch(`${srv.baseUrl}/api/asset/${assetHex}`, {
      headers: crossPortHeaders,
    })
    expect(assetCross.status).toBe(403)

    // Cookie-only /api/backup/export must reject cross-site / same-site requests, and same-origin returns Cache-Control: private, no-store.
    const backupCross = await fetch(`${srv.baseUrl}/api/backup/export`, {
      headers: crossPortHeaders,
    })
    expect(backupCross.status).toBe(403)

    const backupOk = await fetch(`${srv.baseUrl}/api/backup/export`, {
      headers: { 'risu-auth': srv.jwt },
    })
    expect(backupOk.status).toBe(200)
    expect(backupOk.headers.get('cache-control')).toBe('private, no-store')
    await backupOk.arrayBuffer()

    // /api/model-preset/google-service-account/token must return Cache-Control: no-store even on validation error.
    const oauthRes = await fetch(`${srv.baseUrl}/api/model-preset/google-service-account/token`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
      body: JSON.stringify({}),
    })
    expect(oauthRes.status).toBe(400)
    expect(oauthRes.headers.get('cache-control')).toBe('no-store')

    // Log redaction must mask Cookie/Set-Cookie headers, risu-session cookies, and setupCode.
    const postLog = await fetch(`${srv.baseUrl}/api/logs`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
      body: JSON.stringify([{
        timestamp: Date.now(),
        level: 'warn',
        origin: 'client',
        message: 'Cookie: risu-session=sess-leak-123\nSet-Cookie: __Host-risu-session=sess-leak-456; HttpOnly',
        description: '{"setupCode":"setup-leak-789"}',
      }]),
    })
    expect(postLog.status).toBe(200)
    const getLogs = await fetch(`${srv.baseUrl}/api/logs`, {
      headers: { 'risu-auth': srv.jwt },
    })
    const logsText = JSON.stringify(await getLogs.json())
    expect(logsText).not.toContain('sess-leak-123')
    expect(logsText).not.toContain('sess-leak-456')
    expect(logsText).not.toContain('setup-leak-789')

    // On Unix, freshly created SQLite -wal and -shm sidecar files must also be 0600.
    if (process.platform !== 'win32') {
      const saveDir = path.join(srv.tempDir, 'save')
      for (const base of ['risuai.db', 'logs.db', 'request-logs.db', 'model-jobs.db']) {
        for (const suffix of ['', '-wal', '-shm']) {
          const p = path.join(saveDir, `${base}${suffix}`)
          try {
            const st = await fs.lstat(p)
            expect(st.mode & 0o777, `${base}${suffix}`).toBe(0o600)
          } catch (err: any) {
            if (err?.code !== 'ENOENT') throw err
          }
        }
      }
      const modelJobsDirStat = await fs.lstat(path.join(saveDir, 'model-jobs'))
      expect(modelJobsDirStat.mode & 0o777, 'model-jobs dir').toBe(0o700)
    }
  })

  it('hardens Node model-jobs journal/stream/WS CSRF, bounded streaming unzip, inlay bounds, and atomic private writes', async () => {
    const fflate = require('fflate')
    const { createModelJobs } = require('./model-jobs.cjs')
    const {
      unzipHexEntriesBounded,
      isBoundedInlayImageDimensions,
      writePrivateFileAtomicSync,
    } = utils

    // 1. Bounded streaming unzip aborts forged-header deflate zip bombs and raw entry floods
    const hexRegex = /^[0-9a-f]+$/i
    const goodKeyHex = Buffer.from('database/database.bin', 'utf8').toString('hex')
    const bombZip = fflate.zipSync({
      [goodKeyHex]: [new Uint8Array(256 * 1024).fill(0x41), { level: 9 }],
    })
    // Forge uncompressed size (both LFH offset 22 and CDH offset 24) to 1 byte
    const forged = new Uint8Array(bombZip)
    const view = new DataView(forged.buffer, forged.byteOffset, forged.byteLength)
    expect(view.getUint32(0, true)).toBe(0x04034b50)
    view.setUint32(22, 1, true)
    for (let i = 0; i <= forged.length - 46; i++) {
      if (view.getUint32(i, true) === 0x02014b50) {
        view.setUint32(i + 24, 1, true)
      }
    }
    let bombErr: any = null
    try {
      unzipHexEntriesBounded(forged, { hexRegex, maxUnzipBytes: 16 * 1024 })
    } catch (err) {
      bombErr = err
    }
    expect(bombErr?.statusCode).toBe(413)

    // Raw entry flood cap (non-hex entries counted before regex filter)
    const manyNonHex: Record<string, Uint8Array> = {}
    for (let i = 0; i < 15; i++) {
      manyNonHex[`noise-${i}.txt`] = new Uint8Array([1])
    }
    const floodZip = fflate.zipSync(manyNonHex)
    let floodErr: any = null
    try {
      unzipHexEntriesBounded(floodZip, { hexRegex, maxUnzipBytes: 1024 * 1024, maxRawEntries: 10 })
    } catch (err) {
      floodErr = err
    }
    expect(floodErr?.statusCode).toBe(413)

    // Valid stored + deflated hex entries succeed
    const validZip = fflate.zipSync({
      [goodKeyHex]: [new Uint8Array([1, 2, 3, 4]), { level: 9 }],
      [Buffer.from('assets/a.png', 'utf8').toString('hex')]: [new Uint8Array([5, 6]), { level: 0 }],
    })
    const extracted = unzipHexEntriesBounded(validZip, { hexRegex, maxUnzipBytes: 1024 })
    expect(Array.from(extracted[goodKeyHex])).toEqual([1, 2, 3, 4])

    // 2. Inlay compression dimension/pixel bounds
    expect(isBoundedInlayImageDimensions(4096, 4096)).toBe(true)
    expect(isBoundedInlayImageDimensions(16384, 2048)).toBe(true)
    expect(isBoundedInlayImageDimensions(16385, 1)).toBe(false)
    expect(isBoundedInlayImageDimensions(10000, 10000)).toBe(false)
    expect(isBoundedInlayImageDimensions(0, 100)).toBe(false)
    expect(isBoundedInlayImageDimensions(Number.NaN, 100)).toBe(false)

    // 3. writePrivateFileAtomicSync sets 0600 and cleans temp file on failure
    const tmpRoot = await fs.mkdtemp(path.join(os.tmpdir(), 'pocketrisu-wave7-'))
    cleanups.push(() => fs.rm(tmpRoot, { recursive: true, force: true }))
    const secretFile = path.join(tmpRoot, 'oauth.json')
    writePrivateFileAtomicSync(secretFile, JSON.stringify({ refresh_token: 'tok' }))
    if (process.platform !== 'win32') {
      expect((await fs.lstat(secretFile)).mode & 0o777).toBe(0o600)
    }
    const dirTarget = path.join(tmpRoot, 'existing-dir')
    await fs.mkdir(dirTarget)
    expect(() => writePrivateFileAtomicSync(dirTarget, 'x')).toThrow()
    const leftovers = (await fs.readdir(tmpRoot)).filter((name) => name.includes('.tmp.'))
    expect(leftovers).toEqual([])

    // 4. model-jobs: 0700 dir, 0600 db/wal/shm/journal, nosniff on stream, and Sec-Fetch-Site WS block without Origin
    const mjSaveDir = path.join(tmpRoot, 'save')
    await fs.mkdir(mjSaveDir, { recursive: true })
    const upstream = http.createServer((_req, res) => {
      res.writeHead(200, { 'content-type': 'text/plain' })
      res.end('ok-stream')
    })
    await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
    cleanups.push(() => new Promise<void>((resolve) => upstream.close(() => resolve())))
    const upPort = (upstream.address() as net.AddressInfo).port
    const mj = createModelJobs({
      saveDir: mjSaveDir,
      getAllowedPrivateOrigins: async () => new Set([`http://127.0.0.1:${upPort}`]),
    })
    cleanups.push(async () => { mj.close() })

    const created = await mj.createJob({
      chatId: 'chat-wave7',
      targetUrl: `http://127.0.0.1:${upPort}/v1/chat`,
      method: 'POST',
      headers: {},
      body: '{}',
    })
    expect(created.jobId).toBeTruthy()
    await created.runPromise

    if (process.platform !== 'win32') {
      expect((await fs.lstat(path.join(mjSaveDir, 'model-jobs'))).mode & 0o777).toBe(0o700)
      expect((await fs.lstat(path.join(mjSaveDir, 'model-jobs', `${created.jobId}.journal`))).mode & 0o777).toBe(0o600)
      for (const suffix of ['', '-wal', '-shm']) {
        try {
          expect((await fs.lstat(path.join(mjSaveDir, `model-jobs.db${suffix}`))).mode & 0o777).toBe(0o600)
        } catch (err: any) {
          if (err?.code !== 'ENOENT') throw err
        }
      }
    }

    // Verify streamJob emits X-Content-Type-Options: nosniff
    const sentHeaders: Record<string, string> = {}
    const chunks: Buffer[] = []
    const fakeRes: any = {
      headersSent: false,
      statusCode: 200,
      status(code: number) { this.statusCode = code; return this },
      set(k: string, v: string) { sentHeaders[k.toLowerCase()] = v; return this },
      flushHeaders() { this.headersSent = true },
      write(buf: Buffer) { chunks.push(Buffer.from(buf)); return true },
      end() {},
      on() {},
      once() {},
      removeListener() {},
    }
    await mj.streamJob(created.jobId, fakeRes)
    expect(sentHeaders['x-content-type-options']).toBe('nosniff')
    expect(Buffer.concat(chunks).toString('utf8')).toBe('ok-stream')

    // Verify WS upgrade enforces isAllowedWsOrigin even when Origin header is omitted
    const written: string[] = []
    const fakeSocket: any = {
      write(s: string) { written.push(s) },
      destroy() {},
    }
    const handled = await mj.handleWebSocketUpgrade(
      { url: `/api/model-jobs/${created.jobId}/ws`, headers: { 'sec-fetch-site': 'cross-site' } },
      fakeSocket,
      Buffer.alloc(0),
      {
        isAuthorized: async () => true,
        isAllowedWsOrigin: (req: any) => req.headers['sec-fetch-site'] !== 'cross-site',
      },
    )
    expect(handled).toBe(true)
    expect(written.join('')).toContain('403 Forbidden')
  })

  it('enforces wave 8 Node/Rust parity: KV reserved prefixes, PEM ReDoS, URL creds, manifest deflate/fuzzy bounds, model-jobs limits, and Dockerfile hardening', async () => {
    const Database = require('better-sqlite3')
    const zlib = require('zlib')
    const { maskSensitive } = require('./logs.cjs')
    const { createAssetManifestStore } = require('./assetManifestStore.cjs')
    const { createPluginStorageStore } = require('./plugin-storage-store.cjs')
    const { createModelJobs } = require('./model-jobs.cjs')

    // 1. PEM private key masking regex must run in linear time (no catastrophic backtracking)
    const maliciousPem = '-----BEGIN PRIVATE KEY-----'.repeat(600)
    const t0 = Date.now()
    const maskedReDoS = maskSensitive(maliciousPem)
    const elapsedMs = Date.now() - t0
    expect(elapsedMs).toBeLessThan(200)
    expect(maskedReDoS).toBe(maliciousPem)
    expect(maskSensitive('-----BEGIN RSA PRIVATE KEY-----\nSECRET\n-----END RSA PRIVATE KEY-----')).toBe('[REDACTED_PRIVATE_KEY]')

    // 2. validateOutboundTargetUrl must reject credentials embedded in target URL
    await expect(
      utils.validateOutboundTargetUrl('https://user:pass@example.com/v1/chat', {
        lookup: async () => [{ address: '93.184.216.34', family: 4 }],
      }),
    ).rejects.toThrow(/credentials/i)

    // 3. normalizeJSON handles circular objects and __proto__ without prototype pollution
    const circular: any = { ok: 1 }
    circular.self = circular
    const normCircular = utils.normalizeJSON(circular)
    expect(normCircular).toEqual({ ok: 1, self: null })
    const protoSrc = JSON.parse('{"__proto__":{"polluted":true},"a":1}')
    const normProto = utils.normalizeJSON(protoSrc)
    expect(({} as any).polluted).toBeUndefined()
    expect(Object.prototype.hasOwnProperty.call(normProto, '__proto__')).toBe(true)

    // 4. Asset manifest store rejects raw-deflate decompression bombs & bounds fuzzy resolution
    const memDb = new Database(':memory:')
    memDb.exec('CREATE TABLE kv (key TEXT PRIMARY KEY, value BLOB, updated_at INTEGER)')
    const store = createAssetManifestStore(memDb)
    const bombRaw = Buffer.alloc(64 * 1024, 0x61)
    const bombDeflated = zlib.deflateRawSync(bombRaw, { level: 9 })
    const fakeHash = require('crypto').createHash('sha256').update(bombRaw).digest('hex')
    const fakeId = require('crypto').createHash('sha256').update(`module\0m1\0${fakeHash}`).digest('hex')
    memDb.prepare(
      'INSERT INTO asset_manifests (manifest_id, owner_kind, owner_id, format_version, item_count, content_hash, raw_bytes, payload, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)',
    ).run(fakeId, 'module', 'm1', 1, 1, fakeHash, 16, bombDeflated, Date.now())
    expect(() => store.loadItems(fakeId)).toThrow()

    const desc = store.putManifest('module', 'm2', [['hero.png', 'assets/hero.png', 'png']])
    const longName = 'a'.repeat(600)
    const resolved = store.resolveNames([{ kind: 'module', ownerId: 'm2', manifestId: desc.id }], [longName], { maxDistance: 999999 })
    expect(resolved[longName]).toBeUndefined()

    // 5. Plugin storage store rejects snapshot IDs containing '/' or empty string
    const kvMap = new Map<string, Buffer>()
    const pStore = createPluginStorageStore({
      db: memDb,
      kvGet: (k: string) => kvMap.get(k) ?? null,
      kvSet: (k: string, v: Buffer) => { kvMap.set(k, v) },
      kvDel: (k: string) => { kvMap.delete(k) },
      kvDelPrefix: (p: string) => { for (const k of [...kvMap.keys()]) if (k.startsWith(p)) kvMap.delete(k) },
      kvListWithSizes: (p: string) => [...kvMap.entries()].filter(([k]) => k.startsWith(p)).map(([key, v]) => ({ key, size: v.length })),
    })
    expect(() => pStore.snapshotTo('')).toThrow(/Invalid plugin-storage snapshot id/)
    expect(() => pStore.snapshotTo('bad/id')).toThrow(/Invalid plugin-storage snapshot id/)
    expect(() => pStore.restoreFrom('../escape')).toThrow(/Invalid plugin-storage snapshot id/)
    memDb.close()

    // 6. Model-jobs enforces wall-clock streaming deadline on a stalled upstream stream
    const mjDir = await fs.mkdtemp(path.join(os.tmpdir(), 'pocketrisu-wave8-mj-'))
    cleanups.push(() => fs.rm(mjDir, { recursive: true, force: true }))
    const openResponses: http.ServerResponse[] = []
    const slowUpstream = http.createServer((_req, res) => {
      res.writeHead(200, { 'content-type': 'text/plain' })
      res.write('partial')
      openResponses.push(res)
    })
    await new Promise<void>((resolve) => slowUpstream.listen(0, '127.0.0.1', resolve))
    cleanups.push(() => new Promise<void>((resolve) => {
      for (const r of openResponses) {
        try { r.destroy() } catch {}
      }
      slowUpstream.close(() => resolve())
    }))
    const slowPort = (slowUpstream.address() as net.AddressInfo).port
    const mj = createModelJobs({
      saveDir: mjDir,
      getAllowedPrivateOrigins: async () => new Set([`http://127.0.0.1:${slowPort}`]),
    })
    cleanups.push(async () => { mj.close() })
    const timed = await mj.createJob({
      chatId: 'chat-deadline',
      targetUrl: `http://127.0.0.1:${slowPort}/v1/stream`,
      method: 'POST',
      headers: {},
      body: '{}',
      timeoutMs: 80,
    })
    expect(timed.jobId).toBeTruthy()
    await timed.runPromise
    const row = mj.getJob(timed.jobId)
    expect(row?.status).toBe('failed')
    expect(String(row?.error || '')).toMatch(/timed out/i)

    // 7. Live server checks: config/ & __import_stage/ blocked on /api/write, /api/remove, /api/patch;
    //    bad inlay IDs rejected with 400; /api/termux-notify rejects cf-connecting-ip; /api/asset-manifests/resolve rejects >512-char names
    const srv = await startServer()
    for (const blockedKey of ['config/server-backup-path', '__import_stage/evil']) {
      const hexKey = Buffer.from(blockedKey, 'utf8').toString('hex')
      const wRes = await fetch(`${srv.baseUrl}/api/write`, {
        method: 'POST',
        headers: { 'risu-auth': srv.jwt, 'file-path': hexKey, 'content-type': 'application/octet-stream' },
        body: Buffer.from('/tmp/evil'),
      })
      expect(wRes.status, `/api/write ${blockedKey}`).toBe(400)

      const rRes = await fetch(`${srv.baseUrl}/api/remove`, {
        method: 'GET',
        headers: { 'risu-auth': srv.jwt, 'file-path': hexKey },
      })
      expect(rRes.status, `/api/remove ${blockedKey}`).toBe(400)

      const pRes = await fetch(`${srv.baseUrl}/api/patch`, {
        method: 'POST',
        headers: { 'risu-auth': srv.jwt, 'file-path': hexKey, 'content-type': 'application/json' },
        body: JSON.stringify({ patch: [{ op: 'add', path: '/x', value: 1 }], expectedHash: '0' }),
      })
      expect(pRes.status, `/api/patch ${blockedKey}`).toBe(400)
    }

    for (const badInlayKey of ['inlay/../escape', 'inlay/CON', `inlay/${'x'.repeat(205)}`, 'inlay_info/../escape']) {
      const hexKey = Buffer.from(badInlayKey, 'utf8').toString('hex')
      const res = await fetch(`${srv.baseUrl}/api/write`, {
        method: 'POST',
        headers: { 'risu-auth': srv.jwt, 'file-path': hexKey, 'content-type': 'application/octet-stream' },
        body: Buffer.from(JSON.stringify({ type: 'signature', ext: 'txt', data: 'hi' })),
      })
      expect(res.status, `/api/write ${badInlayKey}`).toBe(400)
    }

    const termuxRes = await fetch(`${srv.baseUrl}/api/termux-notify`, {
      method: 'POST',
      headers: {
        'risu-auth': srv.jwt,
        'content-type': 'application/json',
        'cf-connecting-ip': '203.0.113.10',
      },
      body: JSON.stringify({ elapsedMs: 100 }),
    })
    expect(termuxRes.status).toBe(403)

    const manifestRes = await fetch(`${srv.baseUrl}/api/asset-manifests/resolve`, {
      method: 'POST',
      headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
      body: JSON.stringify({ owners: [], names: ['a'.repeat(513)], maxDistance: 999 }),
    })
    expect(manifestRes.status).toBe(400)

    // 8. Dockerfile runtime stage uses clean node:24-slim with pinned cloudflared SHA-256 and no runtime downloadCloudflared
    const repoRoot = path.resolve(__dirname, '../..')
    const dockerfileSrc = await fs.readFile(path.join(repoRoot, 'Dockerfile'), 'utf8')
    expect(dockerfileSrc).toMatch(/^FROM node:24-slim AS runtime$/m)
    expect(dockerfileSrc).toContain('sha256sum -c -')
    const serverSrc = await fs.readFile(path.join(repoRoot, 'server/node/server.cjs'), 'utf8')
    expect(serverSrc).not.toContain('async function downloadCloudflared')
  })
})
