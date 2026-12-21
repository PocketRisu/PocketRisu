import { describe, it, expect, beforeAll, afterAll, vi } from 'vitest'
import http from 'node:http'
import net from 'node:net'
import express from 'express'
import fs from 'node:fs'
import path from 'node:path'
import os from 'node:os'
import WebSocket from 'ws'
import pkg from './model-jobs.cjs'

const { createModelJobs, requestUpstreamStream } = pkg as {
    createModelJobs: (opts: { saveDir: string; logger?: unknown }) => any
    requestUpstreamStream: (targetUrl: string, arg: any) => Promise<{ status: number; body: http.IncomingMessage }>
}

const AUTH_TOKEN = 'test-token'
const SECRET_KEY = 'sk-secret-DO-NOT-PERSIST-1234567890'

// Stub with the same contract as server.cjs checkProxyAuth: sends its own
// error response and returns false when the risu-auth header is missing/wrong.
async function stubAuth(req: any, res: any) {
    if (req.headers['risu-auth'] === AUTH_TOKEN) return true
    res.status(400).send({ error: 'No auth header' })
    return false
}

function listen(server: http.Server): Promise<number> {
    return new Promise((resolve) => {
        server.listen(0, '127.0.0.1', () => {
            resolve((server.address() as any).port)
        })
    })
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

async function readAll(res: Response): Promise<Buffer> {
    const parts: Buffer[] = []
    for await (const chunk of res.body as any) {
        parts.push(Buffer.from(chunk))
    }
    return Buffer.concat(parts)
}

async function waitForStatus(base: string, jobId: string, statuses: string[], timeoutMs = 10_000) {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
        const res = await fetch(`${base}/api/model-jobs/${jobId}`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const meta = await res.json()
        if (statuses.includes(meta.status)) return meta
        await sleep(50)
    }
    throw new Error(`job ${jobId} did not reach ${statuses.join('/')} in time`)
}

describe('model-jobs', () => {
    let saveDir: string
    let store: any
    let appServer: http.Server
    let base: string
    const allowedOrigins = new Set<string>()

    // Mock upstream SSE server: emits `chunks` with `delayMs` between them.
    // Controlled per-test through the shared `upstream` config object.
    let upstreamServer: http.Server
    let upstreamUrl: string
    const upstream: {
        chunks: string[]
        delayMs: number
        hang: boolean
        contentType: string
        status: number
        lastReq: http.IncomingMessage | null
        lastBody: Buffer | null
        closed: boolean
    } = {
        chunks: [],
        delayMs: 20,
        hang: false,
        contentType: 'text/event-stream',
        status: 200,
        lastReq: null,
        lastBody: null,
        closed: false,
    }

    beforeAll(async () => {
        saveDir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-test-'))

        upstreamServer = http.createServer((req, res) => {
            upstream.lastReq = req
            upstream.closed = false
            const bodyParts: Buffer[] = []
            req.on('data', (c) => bodyParts.push(c))
            req.on('end', async () => {
                upstream.lastBody = Buffer.concat(bodyParts)
                res.writeHead(upstream.status, { 'content-type': upstream.contentType })
                res.on('close', () => {
                    upstream.closed = true
                })
                for (const chunk of upstream.chunks) {
                    res.write(chunk)
                    await sleep(upstream.delayMs)
                }
                if (!upstream.hang) res.end()
            })
        })
        upstreamUrl = `http://127.0.0.1:${await listen(upstreamServer)}`

        // Mirror server.cjs's trusted server-side Local Network Mode allowlist callback.
        allowedOrigins.add(new URL(upstreamUrl).origin)
        store = createModelJobs({
            saveDir,
            getAllowedPrivateOrigins: () => allowedOrigins,
        })

        const app = express()
        app.use(express.json({ limit: '10mb' }))
        store.registerRoutes(app, { auth: stubAuth, wsEnabled: true })
        appServer = http.createServer(app)
        appServer.on('upgrade', async (req, socket, head) => {
            const handled = await store.handleWebSocketUpgrade(req, socket, head, {
                isAuthorized: async (r: { headers: Record<string, string> }) => r.headers['risu-auth'] === AUTH_TOKEN,
            })
            if (!handled) socket.destroy()
        })
        base = `http://127.0.0.1:${await listen(appServer)}`
    })

    afterAll(async () => {
        store.close()
        upstreamServer.close()
        appServer.close()
        fs.rmSync(saveDir, { recursive: true, force: true })
    })

    async function createJob(overrides: Record<string, unknown> = {}) {
        const res = await fetch(`${base}/api/model-jobs`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({
                targetUrl: upstreamUrl,
                method: 'POST',
                headers: {
                    authorization: `Bearer ${SECRET_KEY}`,
                    'x-api-key': SECRET_KEY,
                    'content-type': 'application/json',
                    'accept-encoding': 'gzip, deflate',
                },
                // Body is pre-serialized by the client (jobFetch) — the server
                // only accepts string bodies.
                body: JSON.stringify({ messages: [{ role: 'user', content: 'hi' }] }),
                chatId: `chat-${Math.random().toString(36).slice(2)}`,
                generationId: 'gen-1',
                adapterKind: 'openai',
                streaming: true,
                ...overrides,
            }),
        })
        return { status: res.status, json: await res.json() }
    }

    it('rejects unauthenticated requests', async () => {
        const res = await fetch(`${base}/api/model-jobs`, { method: 'POST' })
        expect(res.status).toBe(400)
    })

    it('live stream delivers exact upstream bytes and journal matches', async () => {
        upstream.chunks = ['data: {"a":1}\n\n', 'data: {"b":2}\n\n', 'data: [DONE]\n\n']
        upstream.delayMs = 60
        upstream.hang = false
        const expected = upstream.chunks.join('')

        const { status, json } = await createJob({
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        })
        expect(status).toBe(200)
        const jobId = json.jobId as string
        expect(jobId).toBeTruthy()

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(streamRes.status).toBe(200)
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)

        const meta = await waitForStatus(base, jobId, ['done'])
        expect(meta.upstreamStatus).toBe(200)
        expect(meta.contentType).toBe('text/event-stream')
        expect(meta.bytes).toBe(Buffer.byteLength(expected))
        expect(meta).toMatchObject({
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        })

        // Header capture: upstream status + content-type mirrored on the stream.
        expect(streamRes.headers.get('x-model-job-upstream-status')).toBe('200')
        expect(streamRes.headers.get('content-type')).toContain('text/event-stream')

        const journal = fs.readFileSync(path.join(saveDir, 'model-jobs', `${jobId}.journal`))
        expect(journal.toString('utf-8')).toBe(expected)

        // Recorder contract: upstream is asked for identity encoding and never
        // sees the risu-auth header; provider auth passes through untouched.
        expect(upstream.lastReq!.headers['accept-encoding']).toBe('identity')
        expect(upstream.lastReq!.headers['risu-auth']).toBeUndefined()
        expect(upstream.lastReq!.headers['authorization']).toBe(`Bearer ${SECRET_KEY}`)
    })

    it('detached job completes and replays the full journal afterwards', async () => {
        upstream.chunks = ['data: one\n\n', 'data: two\n\n', 'data: three\n\n']
        upstream.delayMs = 30
        upstream.hang = false
        const expected = upstream.chunks.join('')

        const { json } = await createJob()
        const jobId = json.jobId as string
        // No reader attached — the server must consume upstream on its own.
        await waitForStatus(base, jobId, ['done'])

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)
    })

    it('replay-then-tail: attaching mid-generation receives all bytes exactly', async () => {
        upstream.chunks = Array.from({ length: 8 }, (_, i) => `data: chunk-${i}\n\n`)
        upstream.delayMs = 120
        upstream.hang = false
        const expected = upstream.chunks.join('')

        const { json } = await createJob()
        const jobId = json.jobId as string
        // Let a few chunks land in the journal before attaching.
        await sleep(350)

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)
        await waitForStatus(base, jobId, ['done'])
    })

    it('DELETE aborts a running job and marks it aborted', async () => {
        upstream.chunks = ['data: first\n\n']
        upstream.delayMs = 20
        upstream.hang = true // upstream never ends on its own

        const { json } = await createJob()
        const jobId = json.jobId as string
        await sleep(200)

        const delRes = await fetch(`${base}/api/model-jobs/${jobId}`, {
            method: 'DELETE',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(delRes.status).toBe(200)
        expect((await delRes.json()).aborted).toBe(true)

        const meta = await waitForStatus(base, jobId, ['aborted'])
        expect(meta.status).toBe('aborted')
        // Upstream connection was torn down by the abort.
        const deadline = Date.now() + 3000
        while (!upstream.closed && Date.now() < deadline) await sleep(50)
        expect(upstream.closed).toBe(true)
        upstream.hang = false
    })

    it('enforces one running job per chat (409) and allows a new one after', async () => {
        upstream.chunks = ['data: x\n\n']
        upstream.delayMs = 20
        upstream.hang = true

        const chatId = 'chat-guard'
        const first = await createJob({ chatId })
        expect(first.status).toBe(200)
        const second = await createJob({ chatId })
        expect(second.status).toBe(409)
        expect(second.json.jobId).toBe(first.json.jobId)

        // Different chat is unaffected.
        const other = await createJob({ chatId: 'chat-guard-other' })
        expect(other.status).toBe(200)

        // After the first terminates, the chat can start a new job.
        // (hang stays true until both aborts land, so neither job can slip
        // into 'done' and get DELETEd away before the status poll sees it.)
        for (const id of [first.json.jobId, other.json.jobId]) {
            await fetch(`${base}/api/model-jobs/${id}`, {
                method: 'DELETE',
                headers: { 'risu-auth': AUTH_TOKEN },
            })
            await waitForStatus(base, id, ['aborted'])
        }
        upstream.hang = false
        const third = await createJob({ chatId })
        expect(third.status).toBe(200)
        await waitForStatus(base, third.json.jobId, ['done'])
    })

    it('claim flow: unclaimed listing, claim, then excluded', async () => {
        upstream.chunks = ['data: claimable\n\n']
        upstream.delayMs = 10
        upstream.hang = false

        const { json } = await createJob()
        const jobId = json.jobId as string
        await waitForStatus(base, jobId, ['done'])

        const listRes = await fetch(`${base}/api/model-jobs?unclaimed=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const { jobs } = await listRes.json()
        expect(jobs.some((j: any) => j.id === jobId)).toBe(true)

        const claimRes = await fetch(`${base}/api/model-jobs/${jobId}/claim`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(claimRes.status).toBe(200)

        const meta = await waitForStatus(base, jobId, ['done'])
        expect(meta.claimed).toBe(true)
        const listRes2 = await fetch(`${base}/api/model-jobs?unclaimed=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const after = await listRes2.json()
        expect(after.jobs.some((j: any) => j.id === jobId)).toBe(false)
    })

    it('claiming a running job returns 409', async () => {
        upstream.chunks = ['data: y\n\n']
        upstream.hang = true
        const { json } = await createJob()
        const claimRes = await fetch(`${base}/api/model-jobs/${json.jobId}/claim`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(claimRes.status).toBe(409)
        upstream.hang = false
        await fetch(`${base}/api/model-jobs/${json.jobId}`, {
            method: 'DELETE',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        await waitForStatus(base, json.jobId, ['aborted'])
    })

    it('server restart marks running jobs failed', async () => {
        upstream.chunks = ['data: stale\n\n']
        upstream.hang = true
        const { json } = await createJob()
        const jobId = json.jobId as string
        await sleep(100)

        // A second store on the same save dir simulates a process restart:
        // its boot-time sweep must fail the stale 'running' row.
        const store2 = createModelJobs({ saveDir })
        const meta = store2.getJob(jobId)
        expect(meta.status).toBe('failed')
        expect(meta.error).toBe('server restart')
        store2.close()

        // Clean up the still-live in-memory job from store 1.
        upstream.hang = false
        store.deleteJob(jobId)
    })

    it('relays a non-streaming JSON body and replays it', async () => {
        upstream.chunks = [JSON.stringify({ choices: [{ message: { content: 'hello world' } }] })]
        upstream.delayMs = 0
        upstream.hang = false
        upstream.contentType = 'application/json'
        const expected = upstream.chunks.join('')

        const { json } = await createJob({ streaming: false })
        const jobId = json.jobId as string
        await waitForStatus(base, jobId, ['done'])

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(streamRes.headers.get('content-type')).toContain('application/json')
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)

        // Request body reached upstream as serialized JSON.
        expect(JSON.parse(upstream.lastBody!.toString('utf-8'))).toEqual({
            messages: [{ role: 'user', content: 'hi' }],
        })
        upstream.contentType = 'text/event-stream'
    })

    it('never persists auth headers to SQLite or disk', async () => {
        // Checkpoint WAL so all rows are in the main db file, then scan every
        // file under the save dir for the secret used in every job above.
        const raw = require('better-sqlite3')
        const db = new raw(path.join(saveDir, 'model-jobs.db'))
        db.pragma('wal_checkpoint(TRUNCATE)')
        db.close()

        const files: string[] = []
        const walk = (dir: string) => {
            for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
                const p = path.join(dir, entry.name)
                if (entry.isDirectory()) walk(p)
                else files.push(p)
            }
        }
        walk(saveDir)
        expect(files.length).toBeGreaterThan(0)
        for (const file of files) {
            const content = fs.readFileSync(file)
            expect(content.includes(SECRET_KEY), `secret found in ${file}`).toBe(false)
            expect(content.includes('risu-auth'), `risu-auth found in ${file}`).toBe(false)
        }
    })

    it('rejects invalid target URLs and missing chatId', async () => {
        const bad = await createJob({ targetUrl: 'ftp://example.com/x' })
        expect(bad.status).toBe(400)
        const noChat = await createJob({ chatId: '' })
        expect(noChat.status).toBe(400)
    })

    it('rejects non-POST methods and non-string bodies', async () => {
        for (const method of ['GET', 'PUT', 'DELETE', 'PATCH']) {
            const res = await createJob({ method })
            expect(res.status, `method ${method}`).toBe(400)
        }
        const objBody = await createJob({ body: { messages: [] } })
        expect(objBody.status).toBe(400)
        // No body at all is fine (buffered upstream request without payload).
        upstream.chunks = ['data: nobody\n\n']
        upstream.hang = false
        const noBody = await createJob({ body: undefined })
        expect(noBody.status).toBe(200)
        await waitForStatus(base, noBody.json.jobId, ['done'])
    })

    it('GET /api/model-jobs requires an active or unclaimed filter', async () => {
        const res = await fetch(`${base}/api/model-jobs`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(res.status).toBe(400)
        const active = await fetch(`${base}/api/model-jobs?active=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(active.status).toBe(200)
        expect(Array.isArray((await active.json()).jobs)).toBe(true)
    })

    it('aux jobs skip the per-chat guard and never appear in the active list', async () => {
        upstream.chunks = ['data: long\n\n']
        upstream.delayMs = 20
        upstream.hang = true // keep both jobs running
        const chatId = 'chat-aux-guard'

        const main = await createJob({ chatId })
        expect(main.status).toBe(200)
        // Aux on the SAME chat is allowed (relay-only, not a generation) …
        const aux = await createJob({ chatId, kind: 'aux' })
        expect(aux.status).toBe(200)
        // … while a second main still trips the guard.
        const main2 = await createJob({ chatId })
        expect(main2.status).toBe(409)

        const activeRes = await fetch(`${base}/api/model-jobs?active=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const activeJobs = (await activeRes.json()).jobs as { id: string }[]
        expect(activeJobs.some((j) => j.id === main.json.jobId)).toBe(true)
        expect(activeJobs.some((j) => j.id === aux.json.jobId)).toBe(false)

        for (const jobId of [main.json.jobId, aux.json.jobId]) {
            await fetch(`${base}/api/model-jobs/${jobId}`, {
                method: 'DELETE',
                headers: { 'risu-auth': AUTH_TOKEN },
            })
            await waitForStatus(base, jobId, ['aborted'])
        }
        upstream.hang = false
    })

    it('pending sends register (upsert per chat), list, and clear over HTTP', async () => {
        const reg = await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({ chatId: 'chat-ps-1', generationId: 'gen-a' }),
        })
        expect(reg.status).toBe(200)
        // Same chat again → upsert replaces, not duplicates.
        await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({ chatId: 'chat-ps-1', generationId: 'gen-b' }),
        })
        const listRes = await fetch(`${base}/api/pending-sends`, { headers: { 'risu-auth': AUTH_TOKEN } })
        const listed = (await listRes.json()).pendingSends as { chatId: string, generationId: string }[]
        const mine = listed.filter((p) => p.chatId === 'chat-ps-1')
        expect(mine).toHaveLength(1)
        expect(mine[0].generationId).toBe('gen-b')

        const stale = await fetch(`${base}/api/pending-sends/chat-ps-1/generations`, {
            method: 'DELETE', headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' }, body: JSON.stringify({ generationId: 'gen-a' }),
        })
        expect((await stale.json()).cleared).toBe(false)
        const current = await fetch(`${base}/api/pending-sends`, { headers: { 'risu-auth': AUTH_TOKEN } })
        expect((await current.json()).pendingSends.find((p: any) => p.chatId === 'chat-ps-1')?.generationId).toBe('gen-b')
        const owned = await fetch(`${base}/api/pending-sends/chat-ps-1/generations`, {
            method: 'DELETE', headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' }, body: JSON.stringify({ generationId: 'gen-b' }),
        })
        expect((await owned.json()).cleared).toBe(true)

        await fetch(`${base}/api/pending-sends`, {
            method: 'POST', headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({ chatId: 'chat-ps-1' }),
        })
        const legacy = await fetch(`${base}/api/pending-sends/chat-ps-1/generations`, {
            method: 'DELETE', headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' }, body: JSON.stringify({ generationId: null }),
        })
        expect((await legacy.json()).cleared).toBe(true)

        const del = await fetch(`${base}/api/pending-sends/chat-ps-1`, {
            method: 'DELETE', headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(del.status).toBe(200)
        const after = await fetch(`${base}/api/pending-sends`, { headers: { 'risu-auth': AUTH_TOKEN } })
        expect(((await after.json()).pendingSends as { chatId: string }[])
            .some((p) => p.chatId === 'chat-ps-1')).toBe(false)
        // Missing chatId rejected; unauthenticated rejected.
        const bad = await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({}),
        })
        expect(bad.status).toBe(400)
        const noAuth = await fetch(`${base}/api/pending-sends`)
        expect(noAuth.status).toBe(400)
    })

    it('claim is atomic: exactly one claimer wins', async () => {
        await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({ chatId: 'chat-claim-1', generationId: 'g' }),
        })
        const first = await fetch(`${base}/api/pending-sends/chat-claim-1/claim`, {
            method: 'POST', headers: { 'risu-auth': AUTH_TOKEN },
        })
        const second = await fetch(`${base}/api/pending-sends/chat-claim-1/claim`, {
            method: 'POST', headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect((await first.json()).claimed).toBe(true)
        expect((await second.json()).claimed).toBe(false)
    })

    it('conditionally claims only the discovered generation, including legacy null', async () => {
        const headers = { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' }
        const register = (generationId: string | null) => fetch(`${base}/api/pending-sends`, {
            method: 'POST', headers, body: JSON.stringify({ chatId: 'chat-claim-versioned', generationId }),
        })
        const claim = (generationId: string | null) => fetch(`${base}/api/pending-sends/chat-claim-versioned/generations/claim`, {
            method: 'POST', headers, body: JSON.stringify({ generationId }),
        })
        await register('old')
        await register('new')
        expect((await (await claim('old')).json()).claimed).toBe(false)
        expect((await (await claim(null)).json()).claimed).toBe(false)
        const [first, second] = await Promise.all([claim('new'), claim('new')])
        const outcomes = await Promise.all([first.json(), second.json()])
        expect(outcomes.filter((value) => value.claimed)).toHaveLength(1)
        await register(null)
        expect((await (await claim('new')).json()).claimed).toBe(false)
        expect((await (await claim(null)).json()).claimed).toBe(true)
        const invalid = await fetch(`${base}/api/pending-sends/chat-claim-versioned/generations/claim`, {
            method: 'POST', headers, body: '{}',
        })
        expect(invalid.status).toBe(400)
        expect(invalid.headers.get('ratelimit-limit')).toBe('30')
    })

    it('expired pending sends are swept by the cleanup pass', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-ps-'))
        const localStore = createModelJobs({ saveDir: dir })
        localStore.registerPendingSend({ chatId: 'old-chat', generationId: 'g' })
        // Backdate past the 48h window.
        const raw = require('better-sqlite3')
        const db = new raw(path.join(dir, 'model-jobs.db'))
        db.prepare(`UPDATE pending_sends SET created_at = ?`).run(Date.now() - 3 * 24 * 60 * 60 * 1000)
        db.close()
        localStore.registerPendingSend({ chatId: 'fresh-chat', generationId: 'g' })
        localStore.cleanupTerminalJobs()
        const left = localStore.listPendingSends().map((p: { chatId: string }) => p.chatId)
        expect(left).toEqual(['fresh-chat'])
        localStore.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('a completed aux job stays streamable but is excluded from the unclaimed list', async () => {
        upstream.chunks = ['data: aux-result\n\n']
        upstream.delayMs = 5
        upstream.hang = false

        const aux = await createJob({ kind: 'aux' })
        expect(aux.status).toBe(200)
        const meta = await waitForStatus(base, aux.json.jobId, ['done'])
        expect(meta.kind).toBe('aux')

        // Relay contract: the journal still replays (a reconnecting client
        // resumes from it) …
        const streamRes = await fetch(`${base}/api/model-jobs/${aux.json.jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect((await readAll(streamRes)).toString('utf-8')).toBe('data: aux-result\n\n')

        // … but recovery never sees it: an aux journal is not a chat message.
        const unclaimedRes = await fetch(`${base}/api/model-jobs?unclaimed=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const unclaimedJobs = (await unclaimedRes.json()).jobs as { id: string }[]
        expect(unclaimedJobs.some((j) => j.id === aux.json.jobId)).toBe(false)
    })

    it('enforces one running main job per characterId while allowing concurrent characters and aux jobs', async () => {
        upstream.chunks = ['data: x\n\n']
        upstream.delayMs = 20
        upstream.hang = true

        const charA1 = await createJob({ chatId: 'char-a-chat-1', characterId: 'char-a', generationId: 'gen-a1' })
        expect(charA1.status).toBe(200)
        expect(charA1.json.wsStream).toBe(true)

        // Second chat of the same character is blocked with reason='character'.
        const charA2 = await createJob({ chatId: 'char-a-chat-2', characterId: 'char-a', generationId: 'gen-a2' })
        expect(charA2.status).toBe(409)
        expect(charA2.json.reason).toBe('character')
        expect(charA2.json.chatId).toBe('char-a-chat-1')
        expect(charA2.json.jobId).toBe(charA1.json.jobId)

        // Different character succeeds concurrently.
        const charB1 = await createJob({ chatId: 'char-b-chat-1', characterId: 'char-b', generationId: 'gen-b1' })
        expect(charB1.status).toBe(200)

        // Aux request on char-a also succeeds while char-a main job is running.
        const charAAux = await createJob({ chatId: 'char-a-chat-1', characterId: 'char-a', kind: 'aux', generationId: 'gen-aux' })
        expect(charAAux.status).toBe(200)

        for (const id of [charA1.json.jobId, charB1.json.jobId, charAAux.json.jobId]) {
            await fetch(`${base}/api/model-jobs/${id}`, {
                method: 'DELETE',
                headers: { 'risu-auth': AUTH_TOKEN },
            })
            await waitForStatus(base, id, ['aborted'])
        }
        upstream.hang = false

        // After char-a terminates, its second chat can now start.
        const charA2After = await createJob({ chatId: 'char-a-chat-2', characterId: 'char-a', generationId: 'gen-a2-retry' })
        expect(charA2After.status).toBe(200)
        await waitForStatus(base, charA2After.json.jobId, ['done'])
    })

    it('handles write-stream backpressure drain without crashing', async () => {
        // Each 64 KiB chunk exceeds fs.createWriteStream default highWaterMark (16 KiB),
        // exercising `await once(ws, 'drain', { signal })` in runJob().
        const bigChunk = 'B'.repeat(64 * 1024)
        upstream.chunks = Array.from({ length: 8 }, () => bigChunk)
        upstream.delayMs = 0
        upstream.hang = false

        const { status, json } = await createJob({ characterId: 'char-drain' })
        expect(status).toBe(200)
        const meta = await waitForStatus(base, json.jobId, ['done'])
        expect(meta.status).toBe('done')
        expect(meta.bytes).toBe(bigChunk.length * 8)
    })

    it('streams binary journal over WebSocket with ?offset resume and multi-character concurrency', async () => {
        const wsBase = base.replace(/^http:/, 'ws:')

        function collectWsStream(url: string): Promise<{ headers: any; data: Buffer; end: any }> {
            return new Promise((resolve, reject) => {
                const ws = new WebSocket(url)
                let headers: any = null
                let end: any = null
                const parts: Buffer[] = []
                ws.on('message', (raw, isBinary) => {
                    if (isBinary) {
                        parts.push(Buffer.isBuffer(raw) ? raw : Buffer.from(raw as ArrayBuffer))
                        return
                    }
                    const msg = JSON.parse(raw.toString())
                    if (msg.type === 'headers') headers = msg
                    else if (msg.type === 'end') end = msg
                })
                ws.on('close', () => resolve({ headers, data: Buffer.concat(parts), end }))
                ws.on('error', reject)
            })
        }

        // Auth rejection (401) and missing job (404)
        await expect(collectWsStream(`${wsBase}/api/model-jobs/missing/ws?risu-auth=bad`)).rejects.toThrow(/401/)
        await expect(collectWsStream(`${wsBase}/api/model-jobs/missing/ws?risu-auth=${AUTH_TOKEN}`)).rejects.toThrow(/404/)

        // Dedicated mock server so 4 concurrent characters stream distinct payloads
        // and one character can be aborted mid-stream without disturbing siblings.
        const multiUpstream = http.createServer(async (req, res) => {
            const chunks: Buffer[] = []
            for await (const c of req) chunks.push(c as Buffer)
            const body = JSON.parse(Buffer.concat(chunks).toString())
            const tag = body.tag as string
            res.writeHead(200, { 'content-type': 'text/event-stream' })
            if (tag === 'abort-me') {
                res.write(`data: ${tag}-part1\n\n`)
                // Hold open until aborted
                return
            }
            res.write(`data: ${tag}-1\n\n`)
            await sleep(30)
            res.write(`data: ${tag}-2\n\n`)
            res.end()
        })
        const multiPort = await listen(multiUpstream)
        const multiUrl = `http://127.0.0.1:${multiPort}`
        allowedOrigins.add(multiUrl)

        try {
            const tags = ['char-1', 'char-2', 'char-3', 'abort-me']
            const created = await Promise.all(tags.map((tag) =>
                createJob({
                    targetUrl: multiUrl,
                    chatId: `ws-${tag}`,
                    characterId: `ws-${tag}`,
                    body: JSON.stringify({ tag }),
                })
            ))
            for (const c of created) expect(c.status).toBe(200)

            const wsPromises = created.map((c) =>
                collectWsStream(`${wsBase}/api/model-jobs/${c.json.jobId}/ws?risu-auth=${AUTH_TOKEN}`)
            )

            // Abort only 'abort-me' mid-stream
            await sleep(40)
            const abortId = created[3].json.jobId
            await fetch(`${base}/api/model-jobs/${abortId}`, {
                method: 'DELETE',
                headers: { 'risu-auth': AUTH_TOKEN },
            })

            const results = await Promise.all(wsPromises)
            for (let i = 0; i < 3; i++) {
                expect(results[i].headers.upstreamStatus).toBe(200)
                expect(results[i].headers.contentType).toBe('text/event-stream')
                expect(results[i].end.status).toBe('done')
                expect(results[i].data.toString('utf-8')).toBe(`data: ${tags[i]}-1\n\ndata: ${tags[i]}-2\n\n`)
            }
            expect(results[3].end.status).toBe('aborted')

            // Test ?offset= resume skips initial prefix bytes cleanly
            const fullText = results[0].data.toString('utf-8')
            const resumeOffset = 10
            const resumed = await collectWsStream(
                `${wsBase}/api/model-jobs/${created[0].json.jobId}/ws?risu-auth=${AUTH_TOKEN}&offset=${resumeOffset}`
            )
            expect(resumed.end.status).toBe('done')
            expect(resumed.data.toString('utf-8')).toBe(fullText.slice(resumeOffset))
        } finally {
            allowedOrigins.delete(multiUrl)
            await new Promise((r) => multiUpstream.close(r))
        }
    })
})

// Rotation policy is exercised on a dedicated store so seeded rows cannot
// interfere with (or be evicted by) the HTTP tests above.
describe('model-jobs rotation', () => {
    const DAY = 24 * 60 * 60 * 1000

    function seedTerminal(
        saveDir: string,
        rows: { id: string; claimed: number; endedAt: number; kind?: string; status?: string }[],
    ) {
        const raw = require('better-sqlite3')
        const db = new raw(path.join(saveDir, 'model-jobs.db'))
        const stmt = db.prepare(`
            INSERT INTO model_jobs (id, chat_id, kind, streaming, status, created_at, ended_at, bytes, claimed)
            VALUES (?, ?, ?, 0, ?, ?, ?, 0, ?)
        `)
        for (const row of rows) {
            stmt.run(row.id, `chat-${row.id}`, row.kind ?? 'main', row.status ?? 'done', row.endedAt - 1000, row.endedAt, row.claimed)
        }
        db.close()
    }

    it('age expiry deletes only claimed terminal jobs', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const old = Date.now() - 8 * DAY
        seedTerminal(dir, [
            { id: 'old-claimed', claimed: 1, endedAt: old },
            { id: 'old-unclaimed', claimed: 0, endedAt: old },
            { id: 'fresh-claimed', claimed: 1, endedAt: Date.now() },
        ])
        store.cleanupTerminalJobs()
        expect(store.getJob('old-claimed')).toBeNull()
        // An unclaimed response is never age-expired — an offline client must
        // still be able to recover it after more than 7 days.
        expect(store.getJob('old-unclaimed')).not.toBeNull()
        expect(store.getJob('fresh-claimed')).not.toBeNull()
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('age expiry also deletes unclaimed AUX jobs — nothing ever recovers them', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const old = Date.now() - 8 * DAY
        seedTerminal(dir, [
            { id: 'old-unclaimed-aux', claimed: 0, endedAt: old, kind: 'aux' },
            { id: 'old-unclaimed-main', claimed: 0, endedAt: old },
        ])
        store.cleanupTerminalJobs()
        expect(store.getJob('old-unclaimed-aux')).toBeNull()
        expect(store.getJob('old-unclaimed-main')).not.toBeNull()
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('age expiry deletes unclaimed aborted MAIN jobs — the user stopped them', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const old = Date.now() - 8 * DAY
        seedTerminal(dir, [
            { id: 'old-aborted', claimed: 0, endedAt: old, status: 'aborted' },
            { id: 'old-failed', claimed: 0, endedAt: old, status: 'failed' },
            { id: 'fresh-aborted', claimed: 0, endedAt: Date.now(), status: 'aborted' },
        ])
        store.cleanupTerminalJobs()
        expect(store.getJob('old-aborted')).toBeNull()
        expect(store.getJob('old-failed')).not.toBeNull()
        expect(store.getJob('fresh-aborted')).not.toBeNull()
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('overflow eviction removes unclaimed aborted jobs before unclaimed done ones', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const now = Date.now()
        const rows: { id: string; claimed: number; endedAt: number; status?: string }[] = []
        // Aborted rows are the newest: without the fix the keep order (unclaimed
        // main first, then newest) evicts the oldest done rows instead.
        for (let i = 0; i < 40; i++) rows.push({ id: `done-${i}`, claimed: 0, endedAt: now - 100_000 - i * 1000 })
        for (let i = 0; i < 20; i++) rows.push({ id: `aborted-${i}`, claimed: 0, endedAt: now - i * 1000, status: 'aborted' })
        seedTerminal(dir, rows)
        store.cleanupTerminalJobs()
        // 60 terminal jobs, cap 50 → 10 evicted, all of them aborted.
        for (let i = 0; i < 40; i++) {
            expect(store.getJob(`done-${i}`), `done-${i}`).not.toBeNull()
        }
        for (let i = 0; i < 10; i++) {
            expect(store.getJob(`aborted-${i}`), `aborted-${i}`).not.toBeNull()
        }
        for (let i = 10; i < 20; i++) {
            expect(store.getJob(`aborted-${i}`), `aborted-${i}`).toBeNull()
        }
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('overflow eviction removes claimed jobs before unclaimed ones', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const now = Date.now()
        const rows: { id: string; claimed: number; endedAt: number }[] = []
        for (let i = 0; i < 30; i++) {
            rows.push({ id: `unclaimed-${i}`, claimed: 0, endedAt: now - i * 1000 })
            rows.push({ id: `claimed-${i}`, claimed: 1, endedAt: now - i * 1000 })
        }
        seedTerminal(dir, rows)
        store.cleanupTerminalJobs()
        // 60 terminal jobs, cap 50 → 10 evicted. Keep order is unclaimed-first
        // then newest, so ALL 30 unclaimed survive and the 10 oldest claimed go.
        for (let i = 0; i < 30; i++) {
            expect(store.getJob(`unclaimed-${i}`), `unclaimed-${i}`).not.toBeNull()
        }
        for (let i = 0; i < 20; i++) {
            expect(store.getJob(`claimed-${i}`), `claimed-${i}`).not.toBeNull()
        }
        for (let i = 20; i < 30; i++) {
            expect(store.getJob(`claimed-${i}`), `claimed-${i}`).toBeNull()
        }
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })
})

// PR #95: Node 24's global agent turns on TCP keepalive with a 1s idle and
// 1s probe interval; a middlebox that stops answering probes while the model
// is still thinking kills the socket with ETIMEDOUT (~38s) long before the
// request timeout. The upstream socket must have keepalive turned off before
// the response starts.
describe('model-jobs upstream socket', () => {
    it('disables TCP keepalive on the upstream socket while waiting for headers', async () => {
        const calls: { socket: net.Socket; enable: boolean | undefined }[] = []
        const original = net.Socket.prototype.setKeepAlive
        const spy = vi.spyOn(net.Socket.prototype, 'setKeepAlive').mockImplementation(function (this: net.Socket, enable?: boolean, delay?: number) {
            calls.push({ socket: this, enable })
            return original.call(this, enable, delay)
        })
        let disabledBeforeHeaders = false
        const upstream = http.createServer((req, res) => {
            const clientPort = req.socket.remotePort
            const clientCalls = calls.filter((c) => c.socket.localPort === clientPort)
            disabledBeforeHeaders = clientCalls.length > 0 && clientCalls[clientCalls.length - 1].enable === false
            res.end('ok')
        })
        const port = await listen(upstream)
        try {
            const result = await requestUpstreamStream(`http://127.0.0.1:${port}/`, {
                method: 'GET',
                headers: {},
                timeoutMs: 5_000,
                allowPrivateOrigins: new Set([`http://127.0.0.1:${port}`]),
            })
            result.body.resume()
            expect(result.status).toBe(200)
            expect(disabledBeforeHeaders).toBe(true)
        } finally {
            spy.mockRestore()
            await new Promise((r) => upstream.close(r))
        }
    })
})

describe('model-jobs SSRF and redirect protection', () => {
    it('blocks private/loopback, trailing-dot, IPv6 metadata, and DNS-resolved private targets by default', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-ssrf-'))
        const defaultStore = createModelJobs({
            saveDir: dir,
            lookup: async (host: string) => {
                if (host === 'rebind-private.example') return [{ address: '10.0.0.5', family: 4 }]
                if (host === 'rebind-meta-v6.example') return [{ address: 'fd00:ec2::254', family: 6 }]
                return [{ address: '93.184.216.34', family: 4 }]
            },
        })
        try {
            for (const targetUrl of [
                'http://127.0.0.1:11434/v1/chat/completions',
                'http://localhost.:11434/v1/chat/completions',
                'http://10.0.0.5:8080/v1/chat/completions',
                'http://192.168.1.50:8080/v1/chat/completions',
                'http://169.254.169.254/latest/meta-data/',
                'http://[fd00:ec2::254]/latest/meta-data/',
                'http://[fd00:0ec2:0:0:0:0:0:0254]/latest/meta-data/',
                'http://[fe80::1]/',
                'http://metadata.google.internal./computeMetadata/v1/',
                'https://rebind-private.example/v1/chat/completions',
                'https://rebind-meta-v6.example/v1/chat/completions',
            ]) {
                const res = await defaultStore.createJob({
                    targetUrl,
                    method: 'POST',
                    chatId: `chat-${Math.random().toString(36).slice(2)}`,
                })
                expect(res.httpStatus, targetUrl).toBe(400)
                expect(res.error, targetUrl).toBeTruthy()
            }
        } finally {
            defaultStore.close()
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })

    it('does not auto-follow HTTP redirects from an allowed local model upstream', async () => {
        let secretHits = 0
        const secretSrv = http.createServer((_req, res) => {
            secretHits++
            res.end('secret')
        })
        const secretPort = await listen(secretSrv)

        const redirectSrv = http.createServer((_req, res) => {
            res.writeHead(302, { location: `http://127.0.0.1:${secretPort}/secret` })
            res.end()
        })
        const redirectPort = await listen(redirectSrv)

        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-redir-'))
        const localStore = createModelJobs({
            saveDir: dir,
            getAllowedPrivateOrigins: () => new Set([`http://127.0.0.1:${redirectPort}`]),
        })
        try {
            const created = await localStore.createJob({
                targetUrl: `http://127.0.0.1:${redirectPort}/v1/chat/completions`,
                method: 'POST',
                chatId: 'chat-redir-1',
            })
            expect(created.jobId).toBeTruthy()
            await created.runPromise
            const meta = localStore.getJob(created.jobId)
            expect(meta.upstreamStatus).toBe(302)
            expect(secretHits).toBe(0)
        } finally {
            localStore.close()
            await new Promise((r) => redirectSrv.close(r))
            await new Promise((r) => secretSrv.close(r))
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })
})

describe('model-jobs security and WS heartbeat', () => {
    it('blocks extended cloud metadata and self-SSRF URLs, checks WS Origin, and emits WS ping heartbeats', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-sec-'))
        let appPort = 0
        let slowPort = 0
        const store = createModelJobs({
            saveDir: dir,
            wsHeartbeatMs: 250,
            getExcludedLoopbackPorts: () => new Set([appPort]),
            getAllowedPrivateOrigins: () => new Set([`http://127.0.0.1:${slowPort}`]),
        })

        const app = express()
        app.use(express.json())
        store.registerRoutes(app, {
            auth: async (req: express.Request, res: express.Response) => {
                if (req.headers['risu-auth'] !== 'tok') {
                    res.status(401).end()
                    return false
                }
                return true
            },
            checkSession: (req: express.Request, res: express.Response) => {
                if (req.headers['x-session-id'] === 'stale-session') {
                    res.status(423).json({ error: 'Session deactivated' })
                    return false
                }
                return true
            },
            wsEnabled: true,
        })
        const server = http.createServer(app)
        server.on('upgrade', async (req, socket, head) => {
            const handled = await store.handleWebSocketUpgrade(req, socket, head, {
                isAuthorized: async (r: { headers: Record<string, string> }) => r.headers['risu-auth'] === 'tok',
                isAllowedWsOrigin: (r: express.Request) => r.headers.origin === `http://127.0.0.1:${appPort}`,
            })
            if (!handled) socket.destroy()
        })
        appPort = await listen(server)
        const baseUrl = `http://127.0.0.1:${appPort}`
        const wsBase = `ws://127.0.0.1:${appPort}`

        // Hold the upstream response until the heartbeat has reached the client.
        let releaseUpstream!: () => void
        const waitForHeartbeat = new Promise<void>((resolve) => { releaseUpstream = resolve })
        const slowUpstream = http.createServer((_req, res) => {
            res.writeHead(200, { 'content-type': 'text/plain' })
            void waitForHeartbeat.then(() => {
                res.write('delayed-byte')
                res.end()
            })
        })
        slowPort = await listen(slowUpstream)

        try {
            // Extended metadata & self-SSRF checks
            for (const blockedUrl of [
                'http://169.254.170.2/v2/credentials',
                'http://[fd00:ec2::254]/latest/meta-data/',
                'http://metadata.google.internal/computeMetadata/v1/',
                'http://[::ffff:100.100.100.200]/',
                `http://127.0.0.1:${appPort}/api/read`,
                `http://[::ffff:127.0.0.1]:${appPort}/api/read`,
                `http://localhost:${appPort}/api/read`,
            ]) {
                const res = await fetch(`${baseUrl}/api/model-jobs`, {
                    method: 'POST',
                    headers: { 'risu-auth': 'tok', 'content-type': 'application/json' },
                    body: JSON.stringify({ targetUrl: blockedUrl, chatId: 'c1' }),
                })
                expect(res.status, blockedUrl).toBe(400)
            }

            // Create valid job against slow upstream
            const createdRes = await fetch(`${baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': 'tok', 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: `http://127.0.0.1:${slowPort}/v1/chat`, chatId: 'c-hb' }),
            })
            expect(createdRes.status).toBe(200)
            const { jobId } = await createdRes.json() as { jobId: string }

            // Foreign Origin rejected on WS upgrade (403)
            await expect(new Promise<void>((resolve, reject) => {
                const badWs = new WebSocket(`${wsBase}/api/model-jobs/${jobId}/ws?risu-auth=tok`, {
                    headers: { Origin: 'https://evil.example' },
                })
                badWs.on('unexpected-response', (_req, resp) => {
                    expect(resp.statusCode).toBe(403)
                    resolve()
                })
                badWs.on('open', () => reject(new Error('Expected 403 rejection')))
                badWs.on('error', () => {})
            })).resolves.toBeUndefined()

            // Allowed Origin receives ping heartbeat frame, data, and end
            const { pings, data, endStatus } = await new Promise<{ pings: number; data: string; endStatus: string | null }>((resolve, reject) => {
                const ws = new WebSocket(`${wsBase}/api/model-jobs/${jobId}/ws?risu-auth=tok`, {
                    headers: { Origin: `http://127.0.0.1:${appPort}` },
                })
                let pingCount = 0
                let doneStatus: string | null = null
                const chunks: Buffer[] = []
                ws.on('message', (raw, isBinary) => {
                    if (isBinary) {
                        chunks.push(Buffer.isBuffer(raw) ? raw : Buffer.from(raw as ArrayBuffer))
                        return
                    }
                    const msg = JSON.parse(raw.toString())
                    if (msg.type === 'ping') { pingCount++; releaseUpstream() }
                    else if (msg.type === 'end') doneStatus = msg.status
                })
                ws.on('close', () => resolve({ pings: pingCount, data: Buffer.concat(chunks).toString('utf8'), endStatus: doneStatus }))
                ws.on('error', reject)
            })
            expect(pings).toBeGreaterThanOrEqual(1)
            expect(endStatus).toBe('done')
            expect(data).toBe('delayed-byte')

            // Stale session refused on /claim (423), active session allowed (200)
            const staleClaim = await fetch(`${baseUrl}/api/model-jobs/${jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': 'tok', 'x-session-id': 'stale-session' },
            })
            expect(staleClaim.status).toBe(423)

            const okClaim = await fetch(`${baseUrl}/api/model-jobs/${jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': 'tok', 'x-session-id': 'active-session' },
            })
            expect(okClaim.status).toBe(200)
        } finally {
            releaseUpstream()
            store.close()
            await new Promise((r) => slowUpstream.close(r))
            await new Promise((r) => server.close(r))
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })

    it('migrates legacy schema and persists decoupledStreaming and escapeOutput flags', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-flags-'))
        const Database = require('better-sqlite3')
        const legacyDb = new Database(path.join(dir, 'model-jobs.db'))
        legacyDb.exec(`
            CREATE TABLE model_jobs (
                id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, character_id TEXT, generation_id TEXT,
                adapter_kind TEXT, model TEXT, model_label TEXT, target_origin TEXT,
                kind TEXT NOT NULL DEFAULT 'main', streaming INTEGER NOT NULL DEFAULT 0,
                input_tokens INTEGER, output_tokens INTEGER, max_context INTEGER,
                status TEXT NOT NULL, upstream_status INTEGER, content_type TEXT, error TEXT,
                created_at INTEGER NOT NULL, ended_at INTEGER, bytes INTEGER NOT NULL DEFAULT 0,
                claimed INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO model_jobs (id, chat_id, kind, streaming, status, created_at)
            VALUES ('legacy-job', 'chat-legacy', 'main', 1, 'done', 1000);
        `)
        legacyDb.close()

        const upstream = http.createServer((_req, res) => {
            res.writeHead(200, { 'content-type': 'application/json' })
            res.end(JSON.stringify({ ok: true }))
        })
        await new Promise((r) => upstream.listen(0, '127.0.0.1', r))
        const upstreamPort = (upstream.address() as any).port
        const store = createModelJobs({
            saveDir: dir,
            getAllowedPrivateOrigins: async () => new Set([`http://127.0.0.1:${upstreamPort}`]),
        })
        try {
            const legacy = store.getJob('legacy-job')
            expect(legacy.decoupledStreaming).toBe(false)
            expect(legacy.escapeOutput).toBe(false)

            const created = await store.createJob({
                targetUrl: `http://127.0.0.1:${upstreamPort}/v1/chat`,
                method: 'POST',
                chatId: 'chat-flags',
                generationId: 'gen-flags',
                adapterKind: 'openai-compatible',
                streaming: true,
                decoupledStreaming: true,
                escapeOutput: true,
                body: '{}',
            })
            expect(created.jobId).toBeTruthy()
            await created.runPromise
            const job = store.getJob(created.jobId)
            expect(job.streaming).toBe(true)
            expect(job.decoupledStreaming).toBe(true)
            expect(job.escapeOutput).toBe(true)

            const defaultCreated = await store.createJob({
                targetUrl: `http://127.0.0.1:${upstreamPort}/v1/chat`,
                method: 'POST',
                chatId: 'chat-defaults',
                generationId: 'gen-defaults',
                streaming: false,
                body: '{}',
            })
            await defaultCreated.runPromise
            const defaultJob = store.getJob(defaultCreated.jobId)
            expect(defaultJob.decoupledStreaming).toBe(false)
            expect(defaultJob.escapeOutput).toBe(false)

            // Verify HTTP POST /api/model-jobs forwards decoupledStreaming & escapeOutput too
            const app = express()
            app.use(express.json())
            store.registerRoutes(app, { auth: async () => true })
            const server = http.createServer(app)
            await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
            try {
                const port = (server.address() as net.AddressInfo).port
                const postRes = await fetch(`http://127.0.0.1:${port}/api/model-jobs`, {
                    method: 'POST',
                    headers: { 'content-type': 'application/json' },
                    body: JSON.stringify({
                        targetUrl: `http://127.0.0.1:${upstreamPort}/v1/chat`,
                        method: 'POST',
                        chatId: 'chat-http-flags',
                        generationId: 'gen-http-flags',
                        adapterKind: 'openai-compatible',
                        streaming: true,
                        decoupledStreaming: true,
                        escapeOutput: true,
                        body: '{}',
                    }),
                })
                expect(postRes.status).toBe(200)
                const { jobId } = await postRes.json()
                const httpJob = await waitForStatus(`http://127.0.0.1:${port}`, jobId, ['done'])
                expect(httpJob.streaming).toBe(true)
                expect(httpJob.decoupledStreaming).toBe(true)
                expect(httpJob.escapeOutput).toBe(true)
            } finally {
                await new Promise<void>((resolve) => server.close(() => resolve()))
            }
        } finally {
            store.close()
            await new Promise((r) => upstream.close(r))
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })

    it('includes wsStream: true on 409 conflict responses when WS streaming is enabled', async () => {
        const express = require('express')
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-409-ws-'))
        const upstream = http.createServer((_req, res) => {
            res.writeHead(200, { 'content-type': 'text/plain' })
            // Keep open until aborted
            setTimeout(() => { try { res.end('ok') } catch {} }, 5000)
        })
        await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
        const upstreamPort = (upstream.address() as net.AddressInfo).port
        const store = createModelJobs({
            saveDir: dir,
            getAllowedPrivateOrigins: async () => new Set([`http://127.0.0.1:${upstreamPort}`]),
        })
        try {
            const app = express()
            app.use(express.json())
            store.registerRoutes(app, { auth: async () => true, wsEnabled: true })
            const server = http.createServer(app)
            await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
            try {
                const port = (server.address() as net.AddressInfo).port
                const body = JSON.stringify({
                    targetUrl: `http://127.0.0.1:${upstreamPort}/v1/chat`,
                    method: 'POST',
                    chatId: 'chat-ws-409',
                    generationId: 'gen-1',
                    adapterKind: 'openai-compatible',
                    streaming: true,
                    body: '{}',
                })
                const r1 = await fetch(`http://127.0.0.1:${port}/api/model-jobs`, {
                    method: 'POST', headers: { 'content-type': 'application/json' }, body,
                })
                expect(r1.status).toBe(200)
                const j1 = await r1.json()
                expect(j1.wsStream).toBe(true)

                const r2 = await fetch(`http://127.0.0.1:${port}/api/model-jobs`, {
                    method: 'POST', headers: { 'content-type': 'application/json' }, body,
                })
                expect(r2.status).toBe(409)
                const j2 = await r2.json()
                expect(j2.jobId).toBe(j1.jobId)
                expect(j2.wsStream).toBe(true)

                await fetch(`http://127.0.0.1:${port}/api/model-jobs/${j1.jobId}`, { method: 'DELETE' })
            } finally {
                await new Promise<void>((resolve) => server.close(() => resolve()))
            }
        } finally {
            store.close()
            await new Promise((r) => upstream.close(r))
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })

    it('interpolates normalized numeric deadlineMs in timeout errors when timeoutMs is omitted or invalid', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-timeout-msg-'))
        const openResponses: http.ServerResponse[] = []
        const upstream = http.createServer((_req, res) => {
            res.writeHead(200, { 'content-type': 'text/plain' })
            res.write('partial')
            openResponses.push(res)
        })
        await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
        const upstreamPort = (upstream.address() as net.AddressInfo).port
        const store = createModelJobs({
            saveDir: dir,
            getAllowedPrivateOrigins: async () => new Set([`http://127.0.0.1:${upstreamPort}`]),
        })
        const realSetTimeout = globalThis.setTimeout
        const setTimeoutSpy = vi.spyOn(globalThis, 'setTimeout').mockImplementation(((
            fn: (...args: any[]) => void,
            delay?: number,
            ...args: any[]
        ) => {
            if (delay === 600_000) {
                return realSetTimeout(fn, 60, ...args)
            }
            return realSetTimeout(fn, delay, ...args)
        }) as typeof setTimeout)

        try {
            for (const [label, extra] of [
                ['omitted', {}],
                ['invalid', { timeoutMs: 'not-a-number' }],
                ['non-positive', { timeoutMs: 0 }],
            ] as const) {
                const created = await store.createJob({
                    chatId: `chat-timeout-${label}`,
                    targetUrl: `http://127.0.0.1:${upstreamPort}/v1/stream`,
                    method: 'POST',
                    headers: {},
                    body: '{}',
                    ...extra,
                })
                expect(created.jobId, label).toBeTruthy()
                await created.runPromise
                const row = store.getJob(created.jobId)
                expect(row?.status, label).toBe('failed')
                expect(row?.error, label).toBe('Model job timed out after 600000ms')
                expect(String(row?.error || ''), label).not.toContain('undefinedms')
            }
        } finally {
            setTimeoutSpy.mockRestore()
            store.close()
            for (const r of openResponses) {
                try { r.destroy() } catch {}
            }
            await new Promise<void>((resolve) => upstream.close(() => resolve()))
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })
})
