import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const utils = require('./utils.cjs') as {
    normalizeForwardHeaders: (input: unknown, options?: { crossOrigin: boolean }) => Record<string, string>
    encodeRisuSaveLegacy: (data: unknown) => Uint8Array
    validateOutboundTargetUrl: (url: string, opts?: Record<string, unknown>) => Promise<{ url: URL; addresses: Array<{ address: string; family: number }> }>
    requestSafeUpstreamStream: (url: string, opts?: Record<string, unknown>) => Promise<{ status: number; headers: http.IncomingHttpHeaders; body: http.IncomingMessage }>
}

const HERE = path.dirname(fileURLToPath(import.meta.url))
const SERVER_PATH = path.join(HERE, 'server.cjs')

let tmpDir: string
let base: string
let child: ChildProcessWithoutNullStreams
let upstream: http.Server
let upstreamBase: string
let secretServer: http.Server
let secretBase: string
let secretHits = 0
let lastUpstreamHeaders: http.IncomingHttpHeaders = {}
let stdout = ''
let stderr = ''

function reservePort(): Promise<number> {
    return new Promise((resolve, reject) => {
        const server = net.createServer()
        server.once('error', reject)
        server.listen(0, '127.0.0.1', () => {
            const nextPort = (server.address() as net.AddressInfo).port
            server.close(() => resolve(nextPort))
        })
    })
}

async function waitForServer() {
    const deadline = Date.now() + 10_000
    while (Date.now() < deadline) {
        if (child.exitCode !== null) {
            throw new Error(`server exited early\nstdout:\n${stdout}\nstderr:\n${stderr}`)
        }
        try {
            const res = await fetch(`${base}/api/test_auth`)
            if (res.ok) return
        } catch {
            // not ready yet
        }
        await new Promise((resolve) => setTimeout(resolve, 100))
    }
    throw new Error(`server did not start\nstdout:\n${stdout}\nstderr:\n${stderr}`)
}

async function stopServer() {
    if (!child || child.exitCode !== null) return
    const exited = new Promise<void>((resolve) => child.once('exit', () => resolve()))
    child.kill('SIGTERM')
    await Promise.race([
        exited,
        new Promise<void>((resolve) => setTimeout(resolve, 3000)),
    ])
    if (child.exitCode === null) child.kill('SIGKILL')
}

beforeAll(async () => {
    secretServer = http.createServer((_req, res) => {
        secretHits++
        res.writeHead(200, { 'content-type': 'text/plain' })
        res.end('internal-secret')
    })
    await new Promise<void>((resolve) => secretServer.listen(0, '127.0.0.1', resolve))
    secretBase = `http://127.0.0.1:${(secretServer.address() as net.AddressInfo).port}`

    upstream = http.createServer((req, res) => {
        lastUpstreamHeaders = req.headers
        if (req.url === '/body') {
            const chunks: Buffer[] = []
            req.on('data', (chunk: Buffer) => chunks.push(chunk))
            req.on('end', () => res.end(Buffer.concat(chunks)))
            return
        }
        if (req.url === '/no-content') {
            res.writeHead(204)
            res.end()
            return
        }
        if (req.url === '/redirect-ok') {
            res.writeHead(302, { location: '/echo' })
            res.end()
            return
        }
        if (req.url === '/redirect-secret') {
            res.writeHead(302, { location: `${secretBase}/secret` })
            res.end()
            return
        }
        if (req.url === '/redirect-metadata-v4') {
            res.writeHead(302, { location: 'http://169.254.169.254/latest/meta-data/' })
            res.end()
            return
        }
        if (req.url === '/redirect-metadata-v6') {
            res.writeHead(302, { location: 'http://[fd00:ec2::254]/latest/meta-data/' })
            res.end()
            return
        }
        if (req.url === '/redirect-metadata-dot') {
            res.writeHead(302, { location: 'http://metadata.google.internal./computeMetadata/v1/' })
            res.end()
            return
        }
        if (req.url?.startsWith('/redirect-loop')) {
            res.writeHead(302, { location: '/redirect-loop' })
            res.end()
            return
        }
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ ok: true, headers: req.headers }))
    })
    await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
    upstreamBase = `http://127.0.0.1:${(upstream.address() as net.AddressInfo).port}`

    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'proxy-auth-test-'))
    const port = await reservePort()
    base = `http://127.0.0.1:${port}`
    child = spawn(process.execPath, [SERVER_PATH], {
        cwd: tmpDir,
        env: {
            ...process.env,
            PORT: String(port),
            RISU_TUNNEL_DISABLED: 'true',
            RISU_UPDATE_CHECK: 'false',
            POCKETRISU_BACKUP_INTERVAL_MS: String(60 * 60 * 1000),
        },
    })
    child.stdout.on('data', (chunk) => { stdout += String(chunk) })
    child.stderr.on('data', (chunk) => { stderr += String(chunk) })
    await waitForServer()
}, 30_000)

beforeEach(() => {
    lastUpstreamHeaders = {}
    secretHits = 0
})

afterAll(async () => {
    await stopServer()
    await new Promise<void>((resolve) => upstream.close(() => resolve()))
    await new Promise<void>((resolve) => secretServer.close(() => resolve()))
    fs.rmSync(tmpDir, { recursive: true, force: true })
})

describe('normalizeForwardHeaders', () => {
    it('forwards only representation and negotiation headers when the origin changes', () => {
        const headers = { Accept: 'text/plain', 'Content-Type': 'text/plain', 'X-Provider-Token': 'fixture', 'X-Risu-Tk': 'fixture' }
        expect(utils.normalizeForwardHeaders(headers, { crossOrigin: true })).toEqual({
            Accept: 'text/plain',
            'Content-Type': 'text/plain',
        })
    })

    it('strips control and hop-by-hop headers case-insensitively while preserving custom headers', () => {
        const cleaned = utils.normalizeForwardHeaders({
            'Risu-Auth': 'secret-jwt',
            'Risu-Url': 'https://example.com',
            'Risu-Header': '{}',
            'RISU-TIMEOUT-MS': '5000',
            'Risu-Redirect': 'manual',
            Host: '127.0.0.1:6001',
            Connection: 'keep-alive',
            'Content-Length': '99',
            'Transfer-Encoding': 'chunked',
            Authorization: 'Bearer upstream-key',
            'X-Custom-Header': 'kept',
        })
        expect(cleaned).toEqual({
            Authorization: 'Bearer upstream-key',
            'X-Custom-Header': 'kept',
        })
    })
})

describe('auth, proxy, and backup import validation', () => {
    const pwHash = crypto.createHash('sha256').update('test-pw').digest('hex')
    let token: string | null = null
    let sessionCookie: string | null = null

    async function ensureToken(): Promise<string> {
        if (token) return token
        const authRes = await fetch(`${base}/api/test_auth`)
        const authState = await authRes.json() as { status: string }
        if (authState.status === 'unset') {
            await fetch(`${base}/api/set_password`, {
                method: 'POST',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify({ password: pwHash, setupCode: stderr.match(/Initial setup code \(valid for 15 minutes\): ([0-9a-f]+)/)?.[1] }),
            })
        }
        const loginRes = await fetch(`${base}/api/login`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: pwHash }),
        })
        const data = await loginRes.json() as { token: string }
        token = data.token
        return token
    }

    async function writeDbConfig(dbObj: Record<string, unknown>): Promise<void> {
        const authToken = await ensureToken()
        if (!sessionCookie) {
            const sessRes = await fetch(`${base}/api/session`, {
                method: 'POST',
                headers: { 'risu-auth': authToken, 'x-session-id': 'proxy-auth-test-session' },
            })
            expect(sessRes.status).toBe(200)
            const setCookie = sessRes.headers.get('set-cookie') ?? ''
            const match = setCookie.match(/(risu-session=[^;]+)/)
            sessionCookie = match ? match[1] : ''
        }
        const writeRes = await fetch(`${base}/api/write`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                cookie: sessionCookie,
                'file-path': Buffer.from('database/database.bin', 'utf8').toString('hex'),
                'content-type': 'application/octet-stream',
            },
            body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [], ...dbObj })),
        })
        expect(writeRes.status).toBe(200)
    }

    it('rejects non-string/empty passwords on /api/set_password and non-string on /api/login', async () => {
        const invalidCode = await fetch(`${base}/api/set_password`, {
            method: 'POST',
            headers: { 'content-type': 'application/json', 'x-forwarded-for': '192.0.2.1' },
            body: JSON.stringify({ password: pwHash }),
        })
        expect(invalidCode.status).toBe(403)
        const setupCode = stderr.match(/Initial setup code \(valid for 15 minutes\): ([0-9a-f]+)/)?.[1]
        expect(setupCode).toBeTruthy()
        for (const badBody of [{}, { password: '' }, { password: '   ' }, { password: 12345 }]) {
            const badSet = await fetch(`${base}/api/set_password`, {
                method: 'POST',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify({ ...badBody, setupCode }),
            })
            expect(badSet.status).toBe(400)
        }

        const okSet = await fetch(`${base}/api/set_password`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: pwHash, setupCode }),
        })
        expect(okSet.status).toBe(200)

        const badLogin = await fetch(`${base}/api/login`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: 12345 }),
        })
        expect(badLogin.status).toBe(400)

        const okLogin = await fetch(`${base}/api/login`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: pwHash }),
        })
        expect(okLogin.status).toBe(200)
        const loginData = await okLogin.json() as { token: string }
        expect(typeof loginData.token).toBe('string')
        token = loginData.token
    })

    it('rejects unauthenticated binary uploads before parsing', async () => {
        const response = await fetch(`${base}/api/write`, {
            method: 'POST',
            headers: { 'content-type': 'application/octet-stream' },
            body: Buffer.from('test'),
        })
        expect(response.status).toBe(400)
    })

    it('handles 204 null-body responses on /proxy2 without crashing and strips fallback credentials', async () => {
        const authToken = await ensureToken()
        // Without Local Network Mode enabled, /proxy2 blocks loopback targets by default.
        const blockedByDefault = await fetch(`${base}/proxy2`, {
            method: 'GET',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/echo`),
            },
        })
        expect(blockedByDefault.status).toBe(400)

        // Enable persisted Local Network Mode with only upstreamBase configured.
        await writeDbConfig({
            localNetworkMode: true,
            forceReplaceUrl: `${upstreamBase}/v1`,
        })

        const res204Get = await fetch(`${base}/proxy2`, {
            method: 'GET',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/no-content`),
                'risu-header': encodeURIComponent(JSON.stringify({ 'x-test': '1' })),
            },
        })
        expect(res204Get.status).toBe(204)

        const res204Post = await fetch(`${base}/proxy2`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/no-content`),
                'risu-header': encodeURIComponent(JSON.stringify({ 'content-type': 'application/json' })),
            },
            body: '{}',
        })
        expect(res204Post.status).toBe(204)

        // When risu-header is absent, ambient cookie/risu-auth/origin/x-session-id must NOT reach upstream
        const fallbackRes = await fetch(`${base}/proxy2`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/echo`),
                cookie: 'risu-session=host-secret',
                'x-session-id': 'sess-1',
                'x-user-active': '1',
                origin: base,
                referer: `${base}/chat`,
                'x-custom': 'allowed',
            },
            body: '{}',
        })
        expect(fallbackRes.status).toBe(200)
        expect(lastUpstreamHeaders.cookie).toBeUndefined()
        expect(lastUpstreamHeaders['risu-auth']).toBeUndefined()
        expect(lastUpstreamHeaders['x-session-id']).toBeUndefined()
        expect(lastUpstreamHeaders['x-user-active']).toBeUndefined()
        expect(lastUpstreamHeaders.origin).toBeUndefined()
        expect(lastUpstreamHeaders.referer).toBeUndefined()
        expect(lastUpstreamHeaders['x-custom']).toBe('allowed')

        // Malformed risu-header JSON returns 400 cleanly
        const badHeaderRes = await fetch(`${base}/proxy2`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/echo`),
                'risu-header': '%7Bnot-json',
            },
            body: '{}',
        })
        expect(badHeaderRes.status).toBe(400)

        // Malformed risu-url encoding and unsupported URL schemes return 400 cleanly
        for (const method of ['GET', 'POST'] as const) {
            for (const badTarget of ['%ZZinvalid', 'file:///etc/passwd']) {
                const badUrlRes = await fetch(`${base}/proxy2`, {
                    method,
                    headers: {
                        'risu-auth': authToken,
                        'risu-url': badTarget,
                    },
                    ...(method === 'POST' ? { body: '{}' } : {}),
                })
                expect(badUrlRes.status).toBe(400)
            }
        }
    })

    it('forwards JSON, text, and raw binary through /proxy2', async () => {
        const authToken = await ensureToken()
        await writeDbConfig({ localNetworkMode: true, forceReplaceUrl: `${upstreamBase}/v1` })
        for (const [contentType, body] of [
            ['application/json', Buffer.from('{"message":"hello"}')],
            ['text/plain', Buffer.from('hello')],
            ['application/octet-stream', Buffer.from([0, 255, 1, 128])],
        ] as const) {
            const res = await fetch(`${base}/proxy2`, {
                method: 'POST',
                headers: { 'risu-auth': authToken, 'risu-url': encodeURIComponent(`${upstreamBase}/body`), 'content-type': contentType },
                body,
            })
            expect(res.status).toBe(200)
            expect(Buffer.from(await res.arrayBuffer())).toEqual(body)
        }
    })

    it('rejects oversized nameLen early during /api/backup/import without buffering', async () => {
        const authToken = await ensureToken()
        const fakeZip = Buffer.from('PK\x03\x04\x14\x00\x00\x00\x00\x00zip-payload-ignored')
        const importRes = await fetch(`${base}/api/backup/import`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'content-type': 'application/x-risu-backup',
                'x-session-id': 'proxy-auth-test-session',
                'x-user-active': '1',
            },
            body: fakeZip,
        })
        expect(importRes.ok).toBe(false)
        const text = await importRes.text()
        expect(text).toContain('Invalid backup entry name length')
    })

    it('enforces SSRF policy separation, blocks metadata/trailing-dot/private bypasses, and re-validates every redirect hop', async () => {
        const authToken = await ensureToken()
        // Persist Local Network Mode with upstreamBase plus attempted metadata URLs
        // (metadata/link-local must NEVER be allowed even if stored in database.bin).
        await writeDbConfig({
            localNetworkMode: true,
            forceReplaceUrl: `${upstreamBase}/v1`,
            customModels: [
                { url: 'http://169.254.169.254/latest/meta-data/' },
                { url: 'http://[fd00:ec2::254]/latest/meta-data/' },
                { url: 'http://metadata.google.internal./computeMetadata/v1/' },
            ],
        })

        // Legacy /proxy ALWAYS blocks loopback/private even when Local Network Mode is on.
        const legacyProxyLocal = await fetch(`${base}/proxy`, {
            method: 'GET',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/echo`),
            },
        })
        expect(legacyProxyLocal.status).toBe(400)

        // /proxy2 blocks unconfigured local origins (different port) and PocketRisu's own port.
        for (const unconfigured of [`${secretBase}/secret`, `${base}/api/test_auth`]) {
            const res = await fetch(`${base}/proxy2`, {
                method: 'GET',
                headers: {
                    'risu-auth': authToken,
                    'risu-url': encodeURIComponent(unconfigured),
                },
            })
            expect(res.status).toBe(400)
        }
        expect(secretHits).toBe(0)

        // Cloud metadata (IPv4, IPv6 fd00:ec2::254, link-local, trailing-dot) always blocked on /proxy and /proxy2.
        for (const route of ['/proxy', '/proxy2']) {
            for (const target of [
                'http://169.254.169.254/latest/meta-data/',
                'http://169.254.169.254./latest/meta-data/',
                'http://[fd00:ec2::254]/latest/meta-data/',
                'http://[fd00:0ec2:0:0:0:0:0:0254]/latest/meta-data/',
                'http://[::ffff:169.254.169.254]/latest/meta-data/',
                'http://[::ffff:a9fe:a9fe]/latest/meta-data/',
                'http://[fe80::1]/',
                'http://metadata.google.internal./computeMetadata/v1/',
                'http://metadata.google.internal../computeMetadata/v1/',
                'http://localhost.:8080/api',
            ]) {
                const res = await fetch(`${base}${route}`, {
                    method: 'GET',
                    headers: {
                        'risu-auth': authToken,
                        'risu-url': encodeURIComponent(target),
                    },
                })
                expect(res.status, `${route} -> ${target}`).toBe(400)
            }
        }

        // Safe redirect staying within the allowed local origin succeeds.
        const okRedirect = await fetch(`${base}/proxy2`, {
            method: 'GET',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/redirect-ok`),
            },
        })
        expect(okRedirect.status).toBe(200)

        const manual = await fetch(`${base}/proxy2`, {
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/redirect-ok`),
                'risu-redirect': 'manual',
            },
        })
        expect(manual.status).toBe(502)
        expect(manual.headers.get('location')).toBeNull()

        // Redirects to unconfigured local port, IPv4/IPv6 metadata, trailing-dot metadata, or exceeding hop limit are blocked.
        for (const pathName of [
            '/redirect-secret',
            '/redirect-metadata-v4',
            '/redirect-metadata-v6',
            '/redirect-metadata-dot',
            '/redirect-loop',
        ]) {
            const res = await fetch(`${base}/proxy2`, {
                method: 'GET',
                headers: {
                    'risu-auth': authToken,
                    'risu-url': encodeURIComponent(`${upstreamBase}${pathName}`),
                },
            })
            expect(res.status, `redirect ${pathName}`).toBe(502)
        }
        expect(secretHits).toBe(0)
    })
})

describe('outbound SSRF DNS validation and redirect defaults', () => {
    it('blocks DNS responses resolving to private, loopback, link-local, or IPv6 metadata addresses', async () => {
        const cases: Array<{ address: string; family: number }> = [
            { address: '127.0.0.1', family: 4 },
            { address: '10.0.0.5', family: 4 },
            { address: '172.16.0.10', family: 4 },
            { address: '192.168.1.25', family: 4 },
            { address: '169.254.169.254', family: 4 },
            { address: '100.100.100.200', family: 4 },
            { address: '::1', family: 6 },
            { address: 'fc00::1', family: 6 },
            { address: 'fe80::1', family: 6 },
            { address: 'fd00:ec2::254', family: 6 },
            { address: '::ffff:169.254.169.254', family: 6 },
        ]
        for (const record of cases) {
            await expect(
                utils.validateOutboundTargetUrl('https://rebind.example/v1/chat', {
                    lookup: async () => [record],
                }),
                `DNS -> ${record.address}`,
            ).rejects.toThrow(/Disallowed/)
        }

        // Even when an origin is explicitly in allowPrivateOrigins, DNS resolving to
        // cloud metadata or link-local MUST still be blocked.
        const allowed = new Set(['http://local-llm.example:11434'])
        for (const meta of [
            { address: '169.254.169.254', family: 4 },
            { address: 'fd00:ec2::254', family: 6 },
            { address: 'fe80::1', family: 6 },
        ]) {
            await expect(
                utils.validateOutboundTargetUrl('http://local-llm.example:11434/api/chat', {
                    allowPrivateOrigins: allowed,
                    lookup: async () => [meta],
                }),
                `allowPrivate DNS -> ${meta.address}`,
            ).rejects.toThrow(/Disallowed/)
        }
    })

    it('does not follow HTTP redirects by default in requestSafeUpstreamStream', async () => {
        const allowUpstream = new Set([`${upstreamBase}`])
        const res = await utils.requestSafeUpstreamStream(`${upstreamBase}/redirect-secret`, {
            method: 'GET',
            headers: {},
            allowPrivateOrigins: allowUpstream,
        })
        res.body.resume()
        expect(res.status).toBe(302)
        expect(secretHits).toBe(0)
    })
})
