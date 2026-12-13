import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import { createRequire } from 'node:module'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

// An upstream reply without a body (204 here) must reach the client as is,
// not as a 500 from piping a null body.

const HERE = path.dirname(fileURLToPath(import.meta.url))
const SERVER_PATH = path.join(HERE, 'server.cjs')
const require = createRequire(import.meta.url)
const { encodeRisuSaveLegacy } = require('./utils.cjs')

let tmpDir: string
let base: string
let child: ChildProcessWithoutNullStreams
let token: string
let upstream: http.Server
let upstreamURL: string
let upstreamHits = 0
let stdout = ''
let stderr = ''

function jwt(secret: string) {
    const now = Math.floor(Date.now() / 1000)
    const header = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
    const payload = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
    const sig = crypto.createHmac('sha256', secret)
        .update(`${header}.${payload}`)
        .digest('base64url')
    return `${header}.${payload}.${sig}`
}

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
    upstream = http.createServer((req, res) => {
        upstreamHits++
        req.resume()
        req.on('end', () => {
            res.statusCode = 204
            res.end()
        })
    })
    await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
    upstreamURL = `http://127.0.0.1:${(upstream.address() as net.AddressInfo).port}/no-content`

    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'proxy-no-body-test-'))
    fs.mkdirSync(path.join(tmpDir, 'save'), { recursive: true })
    // Hardened /proxy2 blocks loopback targets unless Local Network Mode explicitly configures the origin.
    fs.writeFileSync(
        path.join(tmpDir, 'save', Buffer.from('database/database.bin').toString('hex')),
        encodeRisuSaveLegacy({
            characters: [],
            localNetworkMode: true,
            forceReplaceUrl: upstreamURL,
        }),
    )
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
    const secret = fs.readFileSync(path.join(tmpDir, 'save', '__jwt_secret'), 'utf-8').trim()
    token = jwt(secret)
}, 30_000)

afterAll(async () => {
    await stopServer()
    await new Promise<void>((resolve) => upstream.close(() => resolve()))
    fs.rmSync(tmpDir, { recursive: true, force: true })
})

describe('/proxy2 with an upstream reply that has no body', () => {
    it('passes a 204 through for POST', async () => {
        upstreamHits = 0
        const res = await fetch(`${base}/proxy2`, {
            method: 'POST',
            headers: {
                'risu-auth': token,
                'risu-url': encodeURIComponent(upstreamURL),
                'content-type': 'application/json',
            },
            body: JSON.stringify({ hello: 'world' }),
        })
        expect(res.status).toBe(204)
        expect(await res.text()).toBe('')
        expect(upstreamHits).toBe(1)
    })

    it('passes a 204 through for GET', async () => {
        upstreamHits = 0
        const res = await fetch(`${base}/proxy2`, {
            headers: {
                'risu-auth': token,
                'risu-url': encodeURIComponent(upstreamURL),
            },
        })
        expect(res.status).toBe(204)
        expect(await res.text()).toBe('')
        expect(upstreamHits).toBe(1)
    })
})
