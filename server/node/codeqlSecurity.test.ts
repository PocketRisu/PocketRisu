import { describe, it, expect, afterEach } from 'vitest'
import { spawn, type ChildProcess } from 'node:child_process'
import crypto from 'node:crypto'
import express from 'express'
import fsSync from 'node:fs'
import fs from 'node:fs/promises'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'

const utils = require('./utils.cjs') as typeof import('./utils.cjs')
const modelJobsPkg = require('./model-jobs.cjs') as {
  createModelJobs: (opts: { saveDir: string; logger?: unknown }) => any
}
const SERVER_PATH = path.resolve(__dirname, 'server.cjs')
const TEST_PASSWORD = 'codeql-sec-test-pass'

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

async function startServer(extraEnv: Record<string, string> = {}): Promise<StartedServer> {
  const tempDir = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-codeql-'))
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
      ...extraEnv,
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
    headers: { 'risu-auth': jwt, 'x-session-id': 'codeql-test-session' },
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

describe('CodeQL security regressions (Node backend)', () => {
  describe('type confusion & parameter tampering', () => {
    it('validates single string inputs and rejects non-Uint8Array save payloads', async () => {
      expect(utils.asSingleString('ok')).toBe('ok')
      expect(utils.asSingleString('')).toBe('')
      expect(utils.asSingleString(['a', 'b'])).toBeNull()
      expect(utils.asSingleString(123)).toBeNull()
      expect(utils.asSingleString({ a: 1 })).toBeNull()
      expect(utils.asSingleString(null)).toBeNull()

      for (const bad of ['RISUSAVE', ['R', 'I', 'S', 'U'], { length: 20 }, 42, null, undefined]) {
        expect(utils.checkHeader(bad as any)).toBe(false)
        expect(utils.hasRemoteBlocks(bad as any)).toBe(false)
        await expect(utils.decodeRisuSave(bad as any)).rejects.toThrow(TypeError)
        await expect(new utils.RisuSaveDecoder().decode(bad as any)).rejects.toThrow(TypeError)
      }
    })

    it('rejects tampered non-binary /api/write bodies, /api/chat-content arrays, and array query params safely', async () => {
      const srv = await startServer()

      for (const [contentType, payload] of [
        ['application/json', JSON.stringify(['a', 'b'])],
        ['text/plain', 'tampered-string'],
        ['application/json', JSON.stringify({ k: 1 })],
      ] as const) {
        const res = await fetch(`${srv.baseUrl}/api/write`, {
          method: 'POST',
          headers: {
            'risu-auth': srv.jwt,
            'cookie': srv.sessionCookie,
            'file-path': hex('assets/tampered.txt'),
            'content-type': contentType,
          },
          body: payload,
        })
        expect(res.status).toBe(400)
        const json = await res.json() as { error?: string }
        expect(json.error).toBe('Binary payload required')
      }

      const chatArrayRes = await fetch(`${srv.baseUrl}/api/chat-content/char-1/0`, {
        method: 'POST',
        headers: {
          'risu-auth': srv.jwt,
          'cookie': srv.sessionCookie,
          'x-chat-id': 'chat-1',
          'content-type': 'application/json',
        },
        body: JSON.stringify(['bad']),
      })
      expect(chatArrayRes.status).toBe(400)

      const updateRes = await fetch(`${srv.baseUrl}/api/update-check?lang=en&lang=ko`)
      expect(updateRes.status).toBe(200)
    })
  })

  describe('timing-safe string comparison (#116/#117 compatibility)', () => {
    it('compares arbitrary length strings safely and rejects non-strings', () => {
      expect(utils.timingSafeStringEqual('', '')).toBe(true)
      expect(utils.timingSafeStringEqual('secret-pw-123', 'secret-pw-123')).toBe(true)
      expect(utils.timingSafeStringEqual('secret-pw-123', 'secret-pw-124')).toBe(false)
      expect(utils.timingSafeStringEqual('secret', 'secret-extra')).toBe(false)
      expect(utils.timingSafeStringEqual('secret-extra', 'secret')).toBe(false)
      expect(utils.timingSafeStringEqual('패스워드🔐', '패스워드🔐')).toBe(true)
      expect(utils.timingSafeStringEqual('패스워드🔐', '패스워드🔑')).toBe(false)
      expect(utils.timingSafeStringEqual(null as any, 'secret')).toBe(false)
      expect(utils.timingSafeStringEqual(['secret'] as any, 'secret')).toBe(false)
      expect(utils.timingSafeStringEqual(123 as any, 123 as any)).toBe(false)
    })
  })

  describe('path injection & directory confinement', () => {
    it('enforces identifier, path boundary, sibling prefix, null-byte, symlink, and system dir guards', async () => {
      expect(utils.isSafeIdentifier('job_123-abc')).toBe(true)
      expect(utils.isSafeIdentifier('')).toBe(false)
      expect(utils.isSafeIdentifier('../escape')).toBe(false)
      expect(utils.isSafeIdentifier('a/b')).toBe(false)
      expect(utils.isSafeIdentifier('a\\b')).toBe(false)
      expect(utils.isSafeIdentifier('bad.id')).toBe(false)
      expect(utils.isSafeIdentifier('a'.repeat(129))).toBe(false)

      const root = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-path-unit-'))
      const sibling = `${root}-evil`
      const outside = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-path-outside-'))
      await fs.mkdir(sibling, { recursive: true })
      cleanups.push(async () => {
        await fs.rm(root, { recursive: true, force: true })
        await fs.rm(sibling, { recursive: true, force: true })
        await fs.rm(outside, { recursive: true, force: true })
      })

      expect(utils.resolvePathInsideDir(root, 'child', 'file.txt')).toBe(path.join(root, 'child', 'file.txt'))
      expect(utils.isPathInsideDir(root, sibling)).toBe(false)
      expect(utils.isPathInsideDir(root, root, { allowEqual: false })).toBe(false)
      expect(utils.isPathInsideDir(root, root, { allowEqual: true })).toBe(true)
      expect(utils.resolveRealAncestorWithinRoot(root, sibling)).toBeNull()
      expect(utils.resolveRealAncestorWithinRoot(root, outside)).toBeNull()
      expect(utils.resolveRealAncestorWithinRoot(root, path.join(root, 'missing', 'file.txt'))).toBe(
        path.join(fsSync.realpathSync(root), 'missing', 'file.txt'),
      )
      expect(() => utils.resolvePathInsideDir(root, '..', 'outside.txt')).toThrow()
      expect(() => utils.resolvePathInsideDir(root, 'bad\0file')).toThrow()

      // Verify symlink escape detection when OS permits symlink creation
      const linkPath = path.join(root, 'escape-link')
      let symlinkCreated = false
      try {
        fsSync.symlinkSync(outside, linkPath, 'dir')
        symlinkCreated = true
      } catch (err: any) {
        if (err?.code !== 'EPERM' && err?.code !== 'EACCES') throw err
      }
      if (symlinkCreated) {
        expect(utils.resolveRealAncestorWithinRoot(root, path.join(linkPath, 'secret.txt'))).toBe(
          path.join(fsSync.realpathSync(outside), 'secret.txt'),
        )
        expect(utils.isPathInsideDir(root, path.join(linkPath, 'secret.txt'))).toBe(false)
        expect(() => utils.resolvePathInsideDir(root, 'escape-link', 'secret.txt')).toThrow()

        // Dangling symlink pointing outside root must fail closed
        const danglingLink = path.join(root, 'dangling-escape')
        fsSync.symlinkSync(path.join(outside, 'does-not-exist'), danglingLink)
        expect(utils.resolveRealAncestorWithinRoot(root, danglingLink)).toBeNull()
        expect(utils.isPathInsideDir(root, danglingLink)).toBe(false)
        expect(() => utils.resolvePathInsideDir(root, 'dangling-escape')).toThrow()
      }

      if (process.platform === 'win32') {
        expect(utils.isRestrictedSystemDir('C:\\')).toBe(true)
        expect(utils.isRestrictedSystemDir(process.env.SystemRoot || 'C:\\Windows')).toBe(true)
      } else {
        expect(utils.isRestrictedSystemDir('/')).toBe(true)
        expect(utils.isRestrictedSystemDir('/etc')).toBe(true)
      }
      expect(utils.isRestrictedSystemDir(path.join(root, 'data', 'backups'))).toBe(false)
    })

    it('confines backup path, backup filename, and save-folder migration endpoints', async () => {
      const outsideBase = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-outside-root-'))
      cleanups.push(() => fs.rm(outsideBase, { recursive: true, force: true }))

      const srv = await startServer()
      const headers = {
        'risu-auth': srv.jwt,
        'cookie': srv.sessionCookie,
        'content-type': 'application/json',
      }

      const invalidBackupPaths = [
        'relative/backups',
        path.join(srv.tempDir, '..', 'escaped-backups'),
        path.join(srv.tempDir, 'data', 'bad\0dir'),
        path.join(srv.tempDir, 'server', 'backups'),
        path.join(srv.tempDir, 'save', 'backups'),
        process.platform === 'win32' ? (process.env.SystemRoot || 'C:\\Windows') : '/etc',
        path.join(outsideBase, 'arbitrary-dir'),
      ]

      for (const badPath of invalidBackupPaths) {
        const res = await fetch(`${srv.baseUrl}/api/backup/server/path`, {
          method: 'PUT',
          headers,
          body: JSON.stringify({ path: badPath }),
        })
        expect(res.status, badPath).toBe(400)
      }

      const arrayBackupPathRes = await fetch(`${srv.baseUrl}/api/backup/server/path`, {
        method: 'PUT',
        headers,
        body: JSON.stringify({ path: [path.join(srv.tempDir, 'data', 'backups')] }),
      })
      expect(arrayBackupPathRes.status).toBe(400)

      const validInTree = path.join(srv.tempDir, 'data', 'backups')
      const okBackupPath = await fetch(`${srv.baseUrl}/api/backup/server/path`, {
        method: 'PUT',
        headers,
        body: JSON.stringify({ path: validInTree }),
      })
      expect(okBackupPath.status).toBe(200)
      // Verify global rate limiter headers are present on API routes
      expect(okBackupPath.headers.get('ratelimit-limit')).toBeTruthy()

      // Backup filename traversal and parameter tampering checks
      for (const badFilename of ['../risu-backup-1.bin', '..\\risu-backup-1.bin', 'not-a-backup.bin']) {
        const enc = encodeURIComponent(badFilename)
        const delRes = await fetch(`${srv.baseUrl}/api/backup/server/${enc}`, {
          method: 'DELETE',
          headers: { 'risu-auth': srv.jwt, 'cookie': srv.sessionCookie },
        })
        expect(delRes.status).toBe(400)

        const dlRes = await fetch(`${srv.baseUrl}/api/backup/server/download/${enc}`, {
          headers: { 'risu-auth': srv.jwt, 'cookie': srv.sessionCookie },
        })
        expect(dlRes.status).toBe(400)
      }

      const restoreBad = await fetch(`${srv.baseUrl}/api/backup/server/restore`, {
        method: 'POST',
        headers,
        body: JSON.stringify({ filename: ['risu-backup-1.bin'] }),
      })
      expect(restoreBad.status).toBe(400)

      // Save-folder migration endpoints confine paths to server root
      const validMigrateDir = path.join(srv.tempDir, 'legacy-save')
      await fs.mkdir(validMigrateDir, { recursive: true })
      const okScan = await fetch(`${srv.baseUrl}/api/migrate/save-folder/scan`, {
        method: 'POST',
        headers,
        body: JSON.stringify({ path: validMigrateDir }),
      })
      expect(okScan.status).toBe(200)

      for (const badMigratePath of [outsideBase, path.join(srv.tempDir, '..', 'outside'), [validMigrateDir]]) {
        const scanRes = await fetch(`${srv.baseUrl}/api/migrate/save-folder/scan`, {
          method: 'POST',
          headers,
          body: JSON.stringify({ path: badMigratePath }),
        })
        expect(scanRes.status).toBe(400)

        const execRes = await fetch(`${srv.baseUrl}/api/migrate/save-folder/execute`, {
          method: 'POST',
          headers,
          body: JSON.stringify({ path: badMigratePath }),
        })
        expect(execRes.status).toBe(400)
      }
    })

    it('allows backup paths inside POCKETRISU_ALLOWED_BACKUP_ROOTS while still rejecting other outside dirs', async () => {
      const allowedRoot = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-allowed-backup-'))
      const otherOutside = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-disallowed-backup-'))
      cleanups.push(async () => {
        await fs.rm(allowedRoot, { recursive: true, force: true })
        await fs.rm(otherOutside, { recursive: true, force: true })
      })

      const srv = await startServer({ POCKETRISU_ALLOWED_BACKUP_ROOTS: allowedRoot })
      const headers = {
        'risu-auth': srv.jwt,
        'cookie': srv.sessionCookie,
        'content-type': 'application/json',
      }

      const okRes = await fetch(`${srv.baseUrl}/api/backup/server/path`, {
        method: 'PUT',
        headers,
        body: JSON.stringify({ path: path.join(allowedRoot, 'custom') }),
      })
      expect(okRes.status).toBe(200)

      const deniedRes = await fetch(`${srv.baseUrl}/api/backup/server/path`, {
        method: 'PUT',
        headers,
        body: JSON.stringify({ path: path.join(otherOutside, 'nope') }),
      })
      expect(deniedRes.status).toBe(400)
    })

    it('rejects unsafe model-job IDs on HTTP routes and journalPath and attaches rate-limit headers', async () => {
      const saveDir = await fs.mkdtemp(path.join(os.tmpdir(), 'risu-mj-sec-'))
      const store = modelJobsPkg.createModelJobs({ saveDir })
      const app = express()
      app.use(express.json())
      store.registerRoutes(app, {
        auth: async () => true,
        checkSession: () => true,
      })
      const httpSrv = http.createServer(app)
      await new Promise<void>((resolve) => httpSrv.listen(0, '127.0.0.1', resolve))
      const port = (httpSrv.address() as net.AddressInfo).port
      const base = `http://127.0.0.1:${port}`

      cleanups.push(async () => {
        await new Promise<void>((resolve) => httpSrv.close(() => resolve()))
        store.close()
        await fs.rm(saveDir, { recursive: true, force: true })
      })

      expect(() => store.journalPath('../escape')).toThrow()
      expect(() => store.journalPath('bad.id')).toThrow()

      const listRes = await fetch(`${base}/api/model-jobs?active=1`)
      expect(listRes.status).toBe(200)
      expect(listRes.headers.get('ratelimit-limit')).toBeTruthy()

      for (const badId of ['..%2Fescape', 'bad.id', 'a'.repeat(129)]) {
        expect((await fetch(`${base}/api/model-jobs/${badId}`)).status).toBe(400)
        expect((await fetch(`${base}/api/model-jobs/${badId}/stream`)).status).toBe(400)
        expect((await fetch(`${base}/api/model-jobs/${badId}/claim`, { method: 'POST' })).status).toBe(400)
        expect((await fetch(`${base}/api/model-jobs/${badId}`, { method: 'DELETE' })).status).toBe(400)
      }
    })
  })

  describe('polynomial ReDoS protection', () => {
    it('evaluates inlay reference regex linearly on adversarial unclosed inputs', () => {
      const INLAY_REF_RE = /\{\{(?:inlay|inlayed|inlayeddata)::([^\r\n{}]+)\}\}/g
      const valid = 'a {{inlay::id-1}} b {{inlayed::id-2}} c {{inlayeddata::id-3}}'
      expect(Array.from(valid.matchAll(INLAY_REF_RE), (m) => m[1])).toEqual(['id-1', 'id-2', 'id-3'])

      const adversarial = '{{{{inlay::a'.repeat(25_000)
      const start = performance.now()
      const matches = adversarial.match(INLAY_REF_RE)
      const elapsedMs = performance.now() - start
      expect(matches).toBeNull()
      expect(elapsedMs).toBeLessThan(100)
    })
  })

  describe('RisuSaveDecoder root prototype guard & ancestor traversal depth bound', () => {
    it('strips prototype pollution keys from ROOT blocks in RisuSaveDecoder', async () => {
      const payload = Buffer.from(
        '{"ok":1,"__proto__":{"p":1},"constructor":{"c":1},"prototype":{"pr":1}}',
        'utf-8',
      )
      const name = Buffer.from('root', 'utf-8')
      const header = Buffer.from('RISUSAVE\0', 'utf-8')
      const lenBuf = Buffer.alloc(4)
      lenBuf.writeUInt32LE(payload.length, 0)
      const raw = Buffer.concat([header, Buffer.from([1, 0, name.length]), name, lenBuf, payload])

      const decoded = await utils.decodeRisuSave(raw)
      expect(decoded.ok).toBe(1)
      expect(Object.hasOwn(decoded, '__proto__')).toBe(false)
      expect(Object.hasOwn(decoded, 'constructor')).toBe(false)
      expect(Object.hasOwn(decoded, 'prototype')).toBe(false)
      expect(({} as any).p).toBeUndefined()
    })

    it('bounds ancestor traversal hops on deep nonexistent paths', () => {
      const root = os.tmpdir()
      const deep = path.join(root, ...Array.from({ length: 300 }, (_, i) => `d${i}`))
      const resolved = utils.resolveRealAncestorPath(deep)
      expect(typeof resolved).toBe('string')
      expect(resolved.endsWith(path.join('d298', 'd299'))).toBe(true)

      const within = utils.resolveRealAncestorWithinRoot(root, deep)
      expect(typeof within).toBe('string')
      expect(within?.endsWith(path.join('d298', 'd299'))).toBe(true)
    })

    it('rejects internal reserved keys (config/ and __import_stage/) on /api/patch and /api/assets/bulk-write', async () => {
      const srv = await startServer()
      for (const reservedKey of ['config/server-backup-path', 'config/inlay-dir-path', '__import_stage/pending']) {
        const patchRes = await fetch(`${srv.baseUrl}/api/patch`, {
          method: 'POST',
          headers: {
            'risu-auth': srv.jwt,
            'cookie': srv.sessionCookie,
            'file-path': hex(reservedKey),
            'content-type': 'application/json',
          },
          body: JSON.stringify({ patch: [], expectedHash: '0' }),
        })
        expect(patchRes.status, `patch ${reservedKey}`).toBe(400)

        const bulkRes = await fetch(`${srv.baseUrl}/api/assets/bulk-write`, {
          method: 'POST',
          headers: {
            'risu-auth': srv.jwt,
            'cookie': srv.sessionCookie,
            'content-type': 'application/json',
          },
          body: JSON.stringify([{ key: reservedKey, value: Buffer.from('x').toString('base64') }]),
        })
        expect(bulkRes.status, `bulk-write ${reservedKey}`).toBe(400)
      }
    })
  })
})
