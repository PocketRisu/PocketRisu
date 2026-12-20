import { afterAll, beforeAll, beforeEach, describe, expect, it } from 'vitest'
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

// /hub-proxy is reachable without auth, so it must only ever talk to the hub:
// a request may not pick its own target, the hub may not send the server
// elsewhere, and the browser's credentials for this server stay here.

const HERE = path.dirname(fileURLToPath(import.meta.url))
const SERVER_PATH = path.join(HERE, 'server.cjs')

// Preloaded into the server: answers DNS lookups for the hub with a public
// test IP (or an attacker-controlled IP when FAKE_HUB_REBIND_FILE is set to
// test DNS-rebinding SSRF protection) and mocks https.request to the pinned
// hub IP so tests never touch the external network.
const FAKE_HUB = `
const dns = require('dns')
const fs = require('fs')
const https = require('https')
const { EventEmitter } = require('events')
const { PassThrough } = require('stream')

const HUB_PUBLIC_IP = '93.184.216.34'
const realLookup = dns.promises.lookup.bind(dns.promises)
dns.promises.lookup = async (hostname, options) => {
    if (hostname === 'sv.risuai.xyz') {
        let addr = HUB_PUBLIC_IP
        const flagFile = process.env.FAKE_HUB_REBIND_FILE
        if (flagFile && fs.existsSync(flagFile)) {
            const override = fs.readFileSync(flagFile, 'utf-8').trim()
            if (override) addr = override
        }
        return options && options.all ? [{ address: addr, family: 4 }] : { address: addr, family: 4 }
    }
    return realLookup(hostname, options)
}

const realHttpsRequest = https.request.bind(https)
https.request = (options, cb) => {
    if (options && options.host === HUB_PUBLIC_IP && options.servername === 'sv.risuai.xyz') {
        const req = new EventEmitter()
        const bodyChunks = []
        req.write = (chunk) => {
            if (chunk !== undefined && chunk !== null) {
                bodyChunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
            }
            return true
        }
        req.setTimeout = () => req
        req.destroy = () => req
        req.end = (chunk) => {
            if (chunk !== undefined && chunk !== null) {
                bodyChunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk))
            }
            const url = new URL(options.path || '/', 'https://sv.risuai.xyz')
            const lowerHeaders = {}
            for (const [k, v] of Object.entries(options.headers || {})) {
                lowerHeaders[k.toLowerCase()] = v
            }
            const res = new PassThrough()
            if (url.pathname === '/echo') {
                res.statusCode = 200
                res.headers = { 'content-type': 'application/json' }
                res.end(JSON.stringify({
                    path: url.pathname,
                    search: url.search,
                    body: Buffer.concat(bodyChunks).toString('base64'),
                    headers: lowerHeaders,
                }))
            } else if (url.pathname === '/') {
                res.statusCode = 200
                res.headers = { 'content-type': 'text/plain' }
                res.end('root')
            } else if (url.pathname === '/redirect-out') {
                res.statusCode = 302
                res.headers = { location: process.env.FAKE_HUB_OUTSIDE_URL }
                res.end()
            } else if (url.pathname === '/redirect-in') {
                res.statusCode = 302
                res.headers = { location: '/landed' }
                res.end()
            } else if (url.pathname === '/landed') {
                res.statusCode = 200
                res.headers = { 'content-type': 'text/plain' }
                res.end('landed')
            } else {
                res.statusCode = 404
                res.headers = { 'content-type': 'text/plain' }
                res.end('not found')
            }
            process.nextTick(() => cb(res))
        }
        return req
    }
    return realHttpsRequest(options, cb)
}
`

let tmpDir: string
let rebindFlagPath: string
let base: string
let child: ChildProcessWithoutNullStreams
let outside: http.Server
let outsideURL: string
let outsideHits = 0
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
            // not listening yet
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
    // Stands for anything that is not the hub (an internal service, metadata endpoint…).
    outside = http.createServer((req, res) => {
        outsideHits++
        res.end('internal-secret')
    })
    await new Promise<void>((resolve) => outside.listen(0, '127.0.0.1', resolve))
    outsideURL = `http://127.0.0.1:${(outside.address() as net.AddressInfo).port}/secret`

    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'hub-proxy-test-'))
    const fakeHubPath = path.join(tmpDir, 'fake-hub.cjs')
    rebindFlagPath = path.join(tmpDir, 'rebind-ip.txt')
    fs.writeFileSync(fakeHubPath, FAKE_HUB)
    const port = await reservePort()
    base = `http://127.0.0.1:${port}`
    child = spawn(process.execPath, ['--require', fakeHubPath, SERVER_PATH], {
        cwd: tmpDir,
        env: {
            ...process.env,
            PORT: String(port),
            RISU_TUNNEL_DISABLED: 'true',
            RISU_UPDATE_CHECK: 'false',
            POCKETRISU_BACKUP_INTERVAL_MS: String(60 * 60 * 1000),
            FAKE_HUB_OUTSIDE_URL: outsideURL,
            FAKE_HUB_REBIND_FILE: rebindFlagPath,
        },
    })
    child.stdout.on('data', (chunk) => { stdout += String(chunk) })
    child.stderr.on('data', (chunk) => { stderr += String(chunk) })
    await waitForServer()
}, 30_000) // longer than waitForServer, so a slow start fails with its own message

beforeEach(() => {
    outsideHits = 0
    if (rebindFlagPath && fs.existsSync(rebindFlagPath)) {
        fs.unlinkSync(rebindFlagPath)
    }
})

afterAll(async () => {
    await stopServer()
    await new Promise<void>((resolve) => outside.close(() => resolve()))
    fs.rmSync(tmpDir, { recursive: true, force: true })
})

describe('/hub-proxy', () => {
    it('preserves the original query and forwards JSON, text and binary bodies', async () => {
        for (const [contentType, body] of [
            ['application/json', Buffer.from('{"message":"hello"}')],
            ['text/plain', Buffer.from('hello')],
            ['application/octet-stream', Buffer.from([0, 255, 1, 128])],
        ] as const) {
            const res = await fetch(`${base}/hub-proxy/echo?a=%2F&a=two`, {
                method: 'POST', headers: { 'content-type': contentType }, body,
            })
            expect(res.status).toBe(200)
            const forwarded = await res.json()
            expect(forwarded.search).toBe('?a=%2F&a=two')
            expect(forwarded.body).toBe(body.toString('base64'))
        }
        const root = await fetch(`${base}/hub-proxy/`)
        expect(root.status).toBe(200)
        expect(await root.text()).toBe('root')
    })

    it('ignores x-risu-node-path and only fetches the hub', async () => {
        const res = await fetch(`${base}/hub-proxy/echo`, {
            headers: { 'x-risu-node-path': encodeURIComponent(outsideURL) },
        })
        expect(res.status).toBe(200)
        const body = await res.json()
        expect(body.path).toBe('/echo')
        expect(body.headers['x-risu-node-path']).toBeUndefined()
        expect(outsideHits).toBe(0)
    })

    it('keeps the session cookie and risu-auth away from the hub', async () => {
        const res = await fetch(`${base}/hub-proxy/echo`, {
            headers: {
                cookie: 'risu-session=local-session',
                'risu-auth': 'local-token',
                'x-risuai-info': 'kept',
            },
        })
        expect(res.status).toBe(200)
        const { headers } = await res.json()
        expect(headers.cookie).toBeUndefined()
        expect(headers['risu-auth']).toBeUndefined()
        expect(headers['x-risuai-info']).toBe('kept')
        expect(headers.origin).toBe('https://sv.risuai.xyz')
    })

    it('refuses a hub redirect to another origin without following it', async () => {
        const res = await fetch(`${base}/hub-proxy/redirect-out`, { redirect: 'manual' })
        expect(res.status).toBe(502)
        expect(res.headers.get('location')).toBeNull()
        const body = await res.text()
        expect(body).toContain('Hub redirected to a different origin')
        expect(body).not.toContain('internal-secret')
        expect(outsideHits).toBe(0)
    })

    it('follows a hub redirect that stays on the hub', async () => {
        const res = await fetch(`${base}/hub-proxy/redirect-in`, { redirect: 'manual' })
        expect(res.status).toBe(200)
        expect(await res.text()).toBe('landed')
    })

    it('rejects protocol-relative and backslash host-confusion paths', async () => {
        const resDoubleSlash = await fetch(`${base}/hub-proxy//evil.example/secret`)
        expect(resDoubleSlash.status).toBe(400)
        const resBackslash = await fetch(`${base}/hub-proxy/\\evil.example/secret`)
        expect(resBackslash.status).toBe(400)
        expect(outsideHits).toBe(0)
    })

    it('blocks hub requests when DNS resolves to loopback or cloud metadata IPs', async () => {
        fs.writeFileSync(rebindFlagPath, '127.0.0.1')
        const loopbackRes = await fetch(`${base}/hub-proxy/echo`)
        expect(loopbackRes.status).toBe(400)

        fs.writeFileSync(rebindFlagPath, '169.254.169.254')
        const imdsRes = await fetch(`${base}/hub-proxy/echo`)
        expect(imdsRes.status).toBe(400)
        expect(outsideHits).toBe(0)
    })

    it('rate-limits GET and POST /hub-proxy requests without failing on X-Forwarded-For', async () => {
        const getRes = await fetch(`${base}/hub-proxy/echo`, {
            headers: { 'x-forwarded-for': '203.0.113.10' },
        })
        expect(getRes.status).toBe(200)
        expect(getRes.headers.get('ratelimit-limit')).toBe('300')
        const remainingAfterGet = Number(getRes.headers.get('ratelimit-remaining'))
        expect(Number.isFinite(remainingAfterGet)).toBe(true)

        const postRes = await fetch(`${base}/hub-proxy/echo`, {
            method: 'POST',
            headers: {
                'content-type': 'application/json',
                'x-forwarded-for': '203.0.113.10',
            },
            body: '{}',
        })
        expect(postRes.status).toBe(200)
        expect(postRes.headers.get('ratelimit-limit')).toBe('300')
        expect(Number(postRes.headers.get('ratelimit-remaining'))).toBe(remainingAfterGet - 1)
    })
})
