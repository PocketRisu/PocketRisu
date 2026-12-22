import { afterEach, describe, expect, test, vi } from 'vitest'
import { makeJobFetch, ModelJobBusyError, ModelJobConnectionLostError, type JobFetchOptions } from './jobFetch'

vi.mock('src/ts/globalApi.svelte', () => ({
    forageStorage: { createAuth: async () => 'test-auth' },
}))

// --- harness ----------------------------------------------------------------
//
// makeJobFetch talks to exactly four server endpoints plus a fallback fetch.
// The harness stubs global fetch with a tiny in-memory server so each test
// declares only the behavior it cares about (creation outcome, stream bytes,
// final job status).

function streamOf(...chunks: string[]): ReadableStream<Uint8Array> {
    const enc = new TextEncoder()
    return new ReadableStream({
        start(c) {
            for (const chunk of chunks) c.enqueue(enc.encode(chunk))
            c.close()
        },
    })
}

interface ServerBehavior {
    create?: { status: number, body?: unknown }
    createReject?: Error
    streamChunks?: string[]
    /** Per-attach chunk sets: successive GET /stream calls consume successive
     *  entries (the last repeats) — for reconnect tests. Overrides streamChunks. */
    streamChunksQueue?: string[][]
    /** Defaults to a healthy stream (content-type + upstream-status 200). */
    streamHeaders?: Record<string, string>
    /** Body of the never-closing kind for abort tests. */
    streamNeverEnds?: boolean
    /** Reject this many GET /stream fetches (network-level) before serving.
     *  Infinity = reject every attach — for retry-exhaustion tests. */
    streamRejectTimes?: number
    /** HTTP status of the GET /stream response itself (default 200). */
    streamHttpStatus?: number
    /** Answer this many GET /stream fetches with a middlebox 504 (no
     *  x-model-job-* headers) before serving — for gateway-timeout tests. */
    streamIntermediaryTimes?: number
    /** GET /api/model-jobs/:id after the stream ends. */
    job?: { status: string, error?: string, bytes?: number }
    /** Successive GET /api/model-jobs/:id responses (last repeats). Overrides job. */
    jobQueue?: { status: string, error?: string, bytes?: number }[]
    jobReject?: Error
}

function setupServer(behavior: ServerBehavior) {
    const calls: { url: string, init?: RequestInit }[] = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        const url = String(input)
        calls.push({ url, init })
        const method = init?.method ?? 'GET'
        if (url === '/api/model-jobs' && method === 'POST') {
            if (behavior.createReject) throw behavior.createReject
            const c = behavior.create ?? { status: 200, body: { jobId: 'job-1' } }
            return new Response(JSON.stringify(c.body ?? {}), { status: c.status })
        }
        if (url === '/api/model-jobs/job-1/stream') {
            if (behavior.streamRejectTimes && behavior.streamRejectTimes > 0) {
                behavior.streamRejectTimes -= 1
                throw new TypeError('Failed to fetch')
            }
            if (behavior.streamIntermediaryTimes && behavior.streamIntermediaryTimes > 0) {
                behavior.streamIntermediaryTimes -= 1
                // A reverse proxy's own error page: no x-model-job-* headers.
                return new Response('<html>504 Gateway Time-out</html>', { status: 504, headers: { 'content-type': 'text/html' } })
            }
            const headers = behavior.streamHeaders ?? {
                'content-type': 'text/event-stream',
                'x-model-job-id': 'job-1',
                'x-model-job-upstream-status': '200',
            }
            let chunks = behavior.streamChunks ?? []
            if (behavior.streamChunksQueue) {
                chunks = behavior.streamChunksQueue.length > 1
                    ? behavior.streamChunksQueue.shift()!
                    : behavior.streamChunksQueue[0] ?? []
            }
            const body = behavior.streamNeverEnds
                ? new ReadableStream<Uint8Array>({ start() { /* never closes */ } })
                : streamOf(...chunks)
            return new Response(body, { status: behavior.streamHttpStatus ?? 200, headers })
        }
        if (url === '/api/model-jobs/job-1' && method === 'DELETE') {
            return new Response('{"success":true}', { status: 200 })
        }
        if (url === '/api/model-jobs/job-1' && method === 'GET') {
            if (behavior.jobReject) throw behavior.jobReject
            let job = behavior.job ?? { status: 'done' }
            if (behavior.jobQueue && behavior.jobQueue.length > 0) {
                job = behavior.jobQueue.length > 1 ? behavior.jobQueue.shift()! : behavior.jobQueue[0]
            }
            return new Response(JSON.stringify(job), { status: 200 })
        }
        if (url === '/api/model-jobs/job-1/claim' && method === 'POST') {
            return new Response('{"success":true}', { status: 200 })
        }
        throw new Error(`unexpected fetch: ${method} ${url}`)
    })
    vi.stubGlobal('fetch', fetchMock)
    return { calls, fetchMock }
}

function makeOpts(overrides: Partial<JobFetchOptions> = {}): JobFetchOptions {
    return {
        realChatId: 'chat-1',
        generationId: 'gen-1',
        adapterKind: 'openai-compatible',
        model: 'provider/model-id',
        modelLabel: 'My Preset',
        inputTokens: 1234,
        outputTokens: 512,
        maxContext: 32768,
        streaming: true,
        timeoutMs: 60_000,
        fallbackFetch: vi.fn(async () => new Response('fallback')) as unknown as typeof fetch,
        ...overrides,
    }
}

function callsFor(calls: { url: string, init?: RequestInit }[], url: string, method = 'GET') {
    return calls.filter((c) => c.url === url && (c.init?.method ?? 'GET') === method)
}

// Drain the response the way the streaming adapters do (body reader), so
// stream errors surface with their original class. (happy-dom's text()/json()
// wrap stream errors in a DOMException, unlike real browsers.)
async function drain(res: Response): Promise<string> {
    const reader = res.body!.getReader()
    const dec = new TextDecoder()
    let out = ''
    while (true) {
        const { done, value } = await reader.read()
        if (done) return out
        out += dec.decode(value, { stream: true })
    }
}

afterEach(() => {
    vi.unstubAllGlobals()
})

// --- tests ------------------------------------------------------------------

describe('makeJobFetch', () => {
    test('streams journal bytes through and claims after a clean done', async () => {
        const { calls } = setupServer({ streamChunks: ['hel', 'lo ', 'world'], job: { status: 'done' } })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
            method: 'POST',
            headers: { authorization: 'Bearer sk-x' },
            body: '{"model":"m"}',
        })
        expect(res.status).toBe(200)
        expect(res.headers.get('content-type')).toBe('text/event-stream')
        expect(await res.text()).toBe('hello world')

        // Job creation carried the request + job metadata and the app auth header.
        const [create] = callsFor(calls, '/api/model-jobs', 'POST')
        expect((create.init?.headers as Record<string, string>)['risu-auth']).toBe('test-auth')
        expect(JSON.parse(create.init?.body as string)).toMatchObject({
            targetUrl: 'https://provider.example/v1/chat',
            method: 'POST',
            headers: { authorization: 'Bearer sk-x' },
            body: '{"model":"m"}',
            chatId: 'chat-1',
            generationId: 'gen-1',
            adapterKind: 'openai-compatible',
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
            streaming: true,
            timeoutMs: 60_000,
        })
        // Claim is fire-and-forget after the verified-done close.
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('mirrors the upstream status onto the returned Response', async () => {
        setupServer({
            streamChunks: ['{"error":"rate limited"}'],
            streamHeaders: { 'content-type': 'application/json', 'x-model-job-upstream-status': '429' },
            job: { status: 'done' },
        })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(res.status).toBe(429)
        expect(res.headers.get('content-type')).toBe('application/json')
        expect(await res.json()).toEqual({ error: 'rate limited' })
    })

    test('missing upstream-status header throws TypeError like a network failure', async () => {
        setupServer({ streamHeaders: { 'content-type': 'text/plain' } })
        await expect(makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(TypeError)
    })

    test('initial stream attach retries a rejected fetch and then delivers (send-then-background resume)', async () => {
        // The tab froze right after job creation; on resume the in-flight
        // attach rejects while the radio is still down. The retry must attach
        // once the network is back — the job kept running server-side.
        const { calls } = setupServer({
            streamRejectTimes: 2,
            streamChunks: ['hello world'],
            job: { status: 'done' },
        })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await res.text()).toBe('hello world')
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(3)
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('initial stream attach exhaustion throws ModelJobConnectionLostError, never the raw TypeError or fallback', async () => {
        const opts = makeOpts({ reconnectBaseDelayMs: 1 })
        setupServer({ streamRejectTimes: Infinity })
        await expect(makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(ModelJobConnectionLostError)
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
    })

    test('an HTTP error from the stream endpoint is definitive — no attach retry', async () => {
        // Only network-level rejections retry; a served response (even an
        // error) is the server's answer and takes the existing path unchanged.
        const { calls } = setupServer({ streamHttpStatus: 500 })
        await expect(makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(TypeError)
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(1)
    })

    test('abort during initial attach retry surfaces the abort', async () => {
        setupServer({ streamRejectTimes: Infinity })
        const controller = new AbortController()
        const pending = makeJobFetch(makeOpts({ reconnectBaseDelayMs: 50 }))('https://provider.example/v1/chat', {
            method: 'POST', body: '{}', signal: controller.signal,
        })
        setTimeout(() => controller.abort(), 5)
        await expect(pending).rejects.toMatchObject({ name: 'AbortError' })
    })

    test('reattaches after a dropped tail and resumes without duplicating bytes', async () => {
        const { calls } = setupServer({
            // First attach delivers a prefix then the connection "drops"; the
            // reattach replays the journal from byte 0 with more appended.
            streamChunksQueue: [['hel'], ['hello world']],
            jobQueue: [{ status: 'running' }, { status: 'done' }],
        })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await res.text()).toBe('hello world') // replayed prefix skipped, not duplicated
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(2)
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('reattaches when a completed job has unread journal bytes', async () => {
        const { calls } = setupServer({
            streamChunksQueue: [['hel'], ['hello world']],
            job: { status: 'done', bytes: 11 },
        })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await drain(res)).toBe('hello world')
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(2)
        await vi.waitFor(() => expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1))
    })

    test('ignores a successful intermediary page when reattaching a journal', async () => {
        const { fetchMock } = setupServer({
            streamChunksQueue: [['hel'], ['hello world']],
            jobQueue: [{ status: 'running' }, { status: 'done', bytes: 11 }],
        })
        let attaches = 0
        vi.stubGlobal('fetch', vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
            if (String(input) === '/api/model-jobs/job-1/stream' && ++attaches === 2) {
                return Promise.resolve(new Response('<html>gateway</html>', { status: 200 }))
            }
            return fetchMock(input, init)
        }))
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await drain(res)).toBe('hello world')
        expect(attaches).toBe(3)
    })

    test('does not claim a completed job when its unread tail cannot be recovered', async () => {
        const { calls } = setupServer({ streamChunks: ['hel'], job: { status: 'done', bytes: 11 } })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow(ModelJobConnectionLostError)
        expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(0)
    })

    test('reattach cycles without progress eventually error the body (끊김 ≠ 완료), no claim', async () => {
        // Server accepts every reattach but the job never progresses nor
        // finishes — the no-progress cap must break the loop.
        const { calls } = setupServer({ streamChunks: ['partial tex'], job: { status: 'running' } })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow(ModelJobConnectionLostError)
        expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(0)
    })

    test('unreachable status check after stream end also counts as connection lost', async () => {
        setupServer({ streamChunks: ['partial'], jobReject: new TypeError('network down') })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        // Asserted by type, not text: the message is localized (language.errors).
        await expect(drain(res)).rejects.toThrow(ModelJobConnectionLostError)
    })

    test('aux jobs forward kind and their own unique key', async () => {
        const { calls } = setupServer({ streamChunks: ['{"ok":true}'], job: { status: 'done' } })
        await makeJobFetch(makeOpts({ jobKind: 'aux', realChatId: 'aux-gen-9' }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        const [create] = callsFor(calls, '/api/model-jobs', 'POST')
        expect(JSON.parse(create.init?.body as string)).toMatchObject({ kind: 'aux', chatId: 'aux-gen-9' })
    })

    test('stream end with failed job errors the body with the job error and claims it', async () => {
        const { calls } = setupServer({ streamChunks: ['par'], job: { status: 'failed', error: 'upstream timeout' } })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow('upstream timeout')
        // The user saw this failure live — claim so the next boot's discovery
        // doesn't insert a duplicate error into the chat.
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('stream end with aborted job does not claim', async () => {
        const { calls } = setupServer({ streamChunks: ['par'], job: { status: 'aborted' } })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow('model job aborted')
        await new Promise((r) => setTimeout(r, 10))
        expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(0)
    })

    test('abort fires a job DELETE', async () => {
        const { calls } = setupServer({ streamNeverEnds: true })
        const controller = new AbortController()
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
            method: 'POST',
            body: '{}',
            signal: controller.signal,
        })
        void res.body!.getReader().read().catch(() => {})
        controller.abort()
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(1)
        })
    })

    test('an abort that lands while the create response is read still DELETEs the job', async () => {
        const { calls, fetchMock } = setupServer({ streamNeverEnds: true })
        const controller = new AbortController()
        // Abort right as the create response comes back: the abort event
        // fires before jobFetch has registered its listener.
        vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
            const res = await fetchMock(input, init)
            if (String(input) === '/api/model-jobs' && (init?.method ?? 'GET') === 'POST') controller.abort()
            return res
        })
        await makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
            method: 'POST', body: '{}', signal: controller.signal,
        }).catch(() => {})
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(1)
        })
    })

    test('an abort while the create body is still arriving finds the job by generation and DELETEs it', async () => {
        const { calls, fetchMock } = setupServer({ streamNeverEnds: true })
        const controller = new AbortController()
        vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs' && method === 'POST') {
                calls.push({ url, init })
                // Headers arrived; the body errors when the request is aborted.
                const body = new ReadableStream<Uint8Array>({
                    start(c) { init?.signal?.addEventListener('abort', () => c.error(new DOMException('The operation was aborted.', 'AbortError'))) },
                })
                setTimeout(() => controller.abort(), 5)
                return new Response(body, { status: 200 })
            }
            if (url === '/api/model-jobs?active=1') {
                calls.push({ url, init })
                return new Response(JSON.stringify({ jobs: [
                    { id: 'job-other', chatId: 'chat-1', generationId: 'gen-other' },
                    { id: 'job-1', chatId: 'chat-1', generationId: 'gen-1' },
                ] }), { status: 200 })
            }
            return fetchMock(input, init)
        })
        await expect(makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
            method: 'POST', body: '{}', signal: controller.signal,
        })).rejects.toMatchObject({ name: 'AbortError' })
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(1)
        })
        expect(callsFor(calls, '/api/model-jobs/job-other', 'DELETE')).toHaveLength(0)
    })

    test('creation 409 for another generation throws ModelJobBusyError and never falls back', async () => {
        setupServer({ create: { status: 409, body: { error: 'busy', jobId: 'job-1', generationId: 'gen-other' } } })
        const opts = makeOpts()
        await expect(makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(ModelJobBusyError)
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
    })

    test('creation 409 without a generationId (older server) still throws ModelJobBusyError', async () => {
        setupServer({ create: { status: 409, body: { error: 'busy', jobId: 'job-1' } } })
        await expect(makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(ModelJobBusyError)
    })

    test('creation 409 for this generation\'s own job reattaches to it instead of failing (issue #87)', async () => {
        // The send pipeline retried after the first attempt lost its stream;
        // the server still holds our job → resume it, no new job, no busy error.
        const { calls } = setupServer({
            create: { status: 409, body: { error: 'busy', jobId: 'job-1', generationId: 'gen-1' } },
            streamChunks: ['resumed'],
            job: { status: 'done' },
        })
        const opts = makeOpts()
        const res = await makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(res.status).toBe(200)
        expect(await res.text()).toBe('resumed')
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(1)
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('a gateway error page on the initial attach retries like a network failure (issue #87)', async () => {
        // The reverse proxy in front of the server gave up on the pre-header
        // wait (thinking model, slow first byte). Its 504 carries no
        // x-model-job-* headers, so it is a transport failure, not our answer.
        const { calls } = setupServer({
            streamIntermediaryTimes: 2,
            streamChunks: ['hello'],
            job: { status: 'done' },
        })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await res.text()).toBe('hello')
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(3)
    })

    test('a headerless 500 on the initial attach stays definitive (server-side auth/handler error, not a gateway)', async () => {
        const { calls } = setupServer({ streamHttpStatus: 500, streamHeaders: { 'content-type': 'application/json' } })
        await expect(makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(TypeError)
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(1)
    })

    test('gateway errors on every initial attach end in ModelJobConnectionLostError, job left running', async () => {
        const { calls } = setupServer({ streamIntermediaryTimes: Infinity })
        await expect(makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(ModelJobConnectionLostError)
        expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(0)
    })

    test('creation network failure falls back to the direct fetch with the same args', async () => {
        setupServer({ createReject: new TypeError('Failed to fetch') })
        const opts = makeOpts()
        const init = { method: 'POST', body: '{}' }
        const res = await makeJobFetch(opts)('https://provider.example/v1/chat', init)
        expect(await res.text()).toBe('fallback')
        expect(opts.fallbackFetch).toHaveBeenCalledWith('https://provider.example/v1/chat', init)
    })

    test('creation 5xx (misbehaving/older server) falls back to the direct fetch', async () => {
        setupServer({ create: { status: 500, body: {} } })
        const opts = makeOpts()
        const res = await makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await res.text()).toBe('fallback')
        expect(opts.fallbackFetch).toHaveBeenCalledTimes(1)
    })

    test('creation abort surfaces the abort instead of falling back', async () => {
        setupServer({ createReject: new DOMException('The operation was aborted.', 'AbortError') })
        const controller = new AbortController()
        controller.abort()
        const opts = makeOpts()
        await expect(makeJobFetch(opts)('https://provider.example/v1/chat', {
            method: 'POST',
            body: '{}',
            signal: controller.signal,
        })).rejects.toThrow('aborted')
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
    })

    test('forwards characterId in POST /api/model-jobs body when provided', async () => {
        const { calls } = setupServer({
            create: { status: 200, body: { jobId: 'job-1' } },
            streamChunks: ['ok'],
            job: { status: 'done' },
        })
        const res = await makeJobFetch(makeOpts({ characterId: 'char-alice' }))('https://provider.example/v1/chat', {
            method: 'POST',
            body: '{}',
        })
        await res.text()
        const createCall = callsFor(calls, '/api/model-jobs', 'POST')[0]
        const sent = JSON.parse(String(createCall.init?.body))
        expect(sent.characterId).toBe('char-alice')
        expect(sent.chatId).toBe('chat-1')
    })

    describe('WebSocket transport', () => {
        class FakeWebSocket {
            static CONNECTING = 0
            static OPEN = 1
            static CLOSING = 2
            static CLOSED = 3
            readyState = 1
            binaryType = 'blob'
            url: string
            onmessage: ((ev: MessageEvent) => void) | null = null
            onerror: ((ev: Event) => void) | null = null
            onclose: ((ev: CloseEvent) => void) | null = null
            closeCalls = 0
            constructor(url: string, onOpen?: (url: string, ws: FakeWebSocket) => void) {
                this.url = url
                if (onOpen) queueMicrotask(() => onOpen(url, this))
            }
            sendText(obj: unknown) {
                this.onmessage?.({ data: JSON.stringify(obj) } as MessageEvent)
            }
            sendBytes(text: string) {
                const bytes = new TextEncoder().encode(text)
                this.onmessage?.({ data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) } as MessageEvent)
            }
            emitClose(code = 1000) {
                this.readyState = 3
                this.onclose?.({ code, reason: '' } as CloseEvent)
            }
            emitErrorAndClose() {
                this.readyState = 3
                this.onerror?.({} as Event)
                this.onclose?.({ code: 1006, reason: '' } as CloseEvent)
            }
            close(code = 1000) {
                this.closeCalls++
                if (this.readyState !== 3) {
                    this.emitClose(code)
                }
            }
        }

        function installWsEnv(onConnect: (url: string, ws: FakeWebSocket) => void) {
            class BoundFakeWebSocket extends FakeWebSocket {
                constructor(url: string) {
                    super(url, onConnect)
                }
            }
            vi.stubGlobal('WebSocket', BoundFakeWebSocket as unknown as typeof WebSocket)
            vi.stubGlobal('location', { protocol: 'http:', host: '127.0.0.1:6001' } as Location)
            return BoundFakeWebSocket
        }

        afterEach(() => {
            vi.unstubAllGlobals()
        })

        test('streams binary chunks over /api/model-jobs/:id/ws when wsStream is true', async () => {
            const { calls } = setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
            })
            let connectedUrl = ''
            installWsEnv((url, ws) => {
                connectedUrl = url
                ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/event-stream' })
                ws.sendBytes('data: one\n\n')
                ws.sendBytes('data: two\n\n')
                ws.sendText({ type: 'end', status: 'done' })
            })

            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })
            expect(res.status).toBe(200)
            expect(res.headers.get('content-type')).toBe('text/event-stream')
            expect(await res.text()).toBe('data: one\n\ndata: two\n\n')
            expect(connectedUrl).toContain('ws://127.0.0.1:6001/api/model-jobs/job-1/ws')
            expect(connectedUrl).toContain('offset=0')
            expect(connectedUrl).toContain('risu-auth=test-auth')
            expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(0)
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })

        test('reconnects mid-stream drop via ?offset=bytesDelivered', async () => {
            setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                job: { status: 'running' },
            })
            const urls: string[] = []
            installWsEnv((url, ws) => {
                urls.push(url)
                ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/plain' })
                if (urls.length === 1) {
                    ws.sendBytes('hello ')
                    // Unexpected drop before { type: 'end' }
                    ws.emitClose(1006)
                } else {
                    ws.sendBytes('world')
                    ws.sendText({ type: 'end', status: 'done' })
                }
            })

            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })
            expect(await res.text()).toBe('hello world')
            expect(urls).toHaveLength(2)
            expect(urls[0]).toContain('offset=0')
            expect(urls[1]).toContain('offset=6')
        })

        test('abort closes active WebSocket synchronously before DELETE /api/model-jobs/:id', async () => {
            const { calls } = setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
            })
            let activeWs: { closeCalls: number } | undefined
            installWsEnv((_url, ws) => {
                activeWs = ws
                ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/plain' })
                ws.sendBytes('partial')
            })

            const controller = new AbortController()
            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
                signal: controller.signal,
            })
            const reader = res.body!.getReader()
            await reader.read()
            controller.abort()
            expect(activeWs?.closeCalls).toBeGreaterThanOrEqual(1)
            await vi.waitFor(() => expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(1))
        })

        test('falls back to HTTP /stream when WebSocket closes before headers arrive', async () => {
            const { calls } = setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                streamChunks: ['http-fallback-chunk'],
                job: { status: 'done' },
            })
            installWsEnv((_url, ws) => {
                ws.emitErrorAndClose()
            })

            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })
            expect(await res.text()).toBe('http-fallback-chunk')
            expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(1)
        })

        test('keeps WS alive across ping heartbeats and reconnects on idle timeout', async () => {
            setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                job: { status: 'running' },
            })
            const urls: string[] = []
            installWsEnv((url, ws) => {
                urls.push(url)
                ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/plain' })
                if (urls.length === 1) {
                    ws.sendBytes('part1 ')
                    setTimeout(() => ws.sendText({ type: 'ping', ts: Date.now() }), 15)
                    setTimeout(() => ws.sendText({ type: 'ping', ts: Date.now() }), 30)
                    // After second ping, go silent past wsIdleTimeoutMs (45ms)
                } else {
                    ws.sendBytes('part2')
                    ws.sendText({ type: 'end', status: 'done' })
                }
            })

            const res = await makeJobFetch(makeOpts({
                reconnectBaseDelayMs: 1,
                wsIdleTimeoutMs: 45,
            }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })
            expect(await res.text()).toBe('part1 part2')
            expect(urls).toHaveLength(2)
            expect(urls[0]).toContain('offset=0')
            expect(urls[1]).toContain('offset=6')
        })

        test('malformed and unknown WS text frames do not refresh the idle timer', async () => {
            const { calls } = setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                job: { status: 'running' },
            })
            const urls: string[] = []
            let noiseTimer: ReturnType<typeof setInterval> | null = null
            const stopNoise = () => {
                if (noiseTimer) {
                    clearInterval(noiseTimer)
                    noiseTimer = null
                }
            }
            installWsEnv((url, ws) => {
                urls.push(url)
                ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/plain' })
                if (urls.length === 1) {
                    ws.sendBytes('part1 ')
                    noiseTimer = setInterval(() => {
                        ws.onmessage?.({ data: '{not-json' } as MessageEvent)
                        ws.sendText({ type: 'noise' })
                    }, 10)
                } else {
                    stopNoise()
                    ws.sendBytes('part2')
                    ws.sendText({ type: 'end', status: 'done' })
                }
            })
            const started = Date.now()
            try {
                const res = await makeJobFetch(makeOpts({
                    reconnectBaseDelayMs: 1,
                    wsIdleTimeoutMs: 60,
                }))('https://provider.example/v1/chat', {
                    method: 'POST',
                    body: '{}',
                })
                expect(await res.text()).toBe('part1 part2')
                expect(urls).toHaveLength(2)
                expect(urls[1]).toContain('offset=6')
                // Continuous garbage frames every 10ms must not keep the first
                // socket alive past the 60ms idle timeout.
                expect(Date.now() - started).toBeLessThan(400)
                expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(0)
            } finally {
                stopNoise()
            }
        })

        test('WS end before headers rejects immediately, claims failed jobs, and skips HTTP fallback', async () => {
            const { calls } = setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                streamChunks: ['http-fallback-chunk'],
                job: { status: 'done' },
            })
            const sockets: FakeWebSocket[] = []
            installWsEnv((_url, ws) => {
                sockets.push(ws)
                ws.sendText({ type: 'end', status: 'failed', error: 'Job not found' })
            })
            const opts = makeOpts({ reconnectBaseDelayMs: 1 })
            await expect(makeJobFetch(opts)('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })).rejects.toThrow('Job not found')
            expect(sockets).toHaveLength(1)
            expect(sockets[0].closeCalls).toBeGreaterThanOrEqual(1)
            expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(0)
            expect(opts.fallbackFetch).not.toHaveBeenCalled()
            await vi.waitFor(() => {
                expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
            })
        })

        test('WS end done before headers claims the completed job and skips HTTP fallback', async () => {
            const { calls } = setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                streamChunks: ['http-fallback-chunk'],
                job: { status: 'done' },
            })
            const sockets: FakeWebSocket[] = []
            installWsEnv((_url, ws) => {
                sockets.push(ws)
                ws.sendText({ type: 'end', status: 'done' })
            })
            const opts = makeOpts({ reconnectBaseDelayMs: 1 })
            await expect(makeJobFetch(opts)('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })).rejects.toThrow('model job done')
            expect(sockets).toHaveLength(1)
            expect(sockets[0].closeCalls).toBeGreaterThanOrEqual(1)
            expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(0)
            expect(opts.fallbackFetch).not.toHaveBeenCalled()
            await vi.waitFor(() => {
                expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
            })
        })

        test('reattaches at offset when WS drops while server job is done with unread tail bytes', async () => {
            setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                job: { status: 'done', bytes: 11 },
            })
            const urls: string[] = []
            installWsEnv((url, ws) => {
                urls.push(url)
                ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/plain' })
                if (urls.length === 1) {
                    ws.sendBytes('hello ') // 6 bytes delivered out of 11 total
                    ws.emitClose(1006)
                } else {
                    ws.sendBytes('world') // remaining 5 bytes
                    ws.sendText({ type: 'end', status: 'done' })
                }
            })

            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })
            expect(await res.text()).toBe('hello world')
            expect(urls).toHaveLength(2)
            expect(urls[1]).toContain('offset=6')
        })

        test('msgChain error closes wsConn cleanly without hanging', async () => {
            setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                job: { status: 'failed', error: 'ws frame error' },
            })
            installWsEnv((_url, ws) => {
                ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/plain' })
                const badBlob = new Blob(['bad'])
                Object.defineProperty(badBlob, 'arrayBuffer', {
                    value: () => Promise.reject(new Error('corrupt blob')),
                })
                ws.onmessage?.({ data: badBlob } as MessageEvent)
                ws.emitClose(1006)
            })

            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })
            await expect(res.text()).rejects.toThrow('ws frame error')
        })

        test('tryWsReattach closes nextConn when aborted while waiting for headers', async () => {
            setupServer({
                create: { status: 200, body: { jobId: 'job-1', wsStream: true } },
                job: { status: 'running' },
            })
            const sockets: FakeWebSocket[] = []
            const ac = new AbortController()
            installWsEnv((_url, ws) => {
                sockets.push(ws)
                if (sockets.length === 1) {
                    ws.sendText({ type: 'headers', jobId: 'job-1', status: 'running', upstreamStatus: 200, contentType: 'text/plain' })
                    ws.sendBytes('part1 ')
                    ws.emitClose(1006)
                } else {
                    // Abort while tryWsReattach is awaiting nextConn.next()
                    queueMicrotask(() => ac.abort())
                }
            })

            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
                signal: ac.signal,
            })
            await expect(res.text()).rejects.toMatchObject({ name: 'AbortError' })
            expect(sockets).toHaveLength(2)
            expect(sockets[1].closeCalls).toBeGreaterThanOrEqual(1)
        })
    })

    describe('abort and pre-header failure parity (#119)', () => {
        test('already-aborted signal rejects before POST /api/model-jobs', async () => {
            const { calls } = setupServer({})
            const ac = new AbortController()
            ac.abort()
            await expect(makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
                signal: ac.signal,
            })).rejects.toMatchObject({ name: 'AbortError' })
            expect(calls).toHaveLength(0)
        })

        test('abort during POST /api/model-jobs looks up and deletes own active job', async () => {
            const ac = new AbortController()
            const calls: string[] = []
            vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
                const url = String(input)
                const method = init?.method ?? 'GET'
                calls.push(`${method} ${url}`)
                if (url === '/api/model-jobs' && method === 'POST') {
                    ac.abort()
                    throw new DOMException('aborted', 'AbortError')
                }
                if (url === '/api/model-jobs?active=1' && method === 'GET') {
                    return new Response(JSON.stringify({
                        jobs: [{ id: 'job/special', chatId: 'chat-1', generationId: 'gen-1' }],
                    }), { status: 200 })
                }
                if (url === '/api/model-jobs/job%2Fspecial' && method === 'DELETE') {
                    return new Response('{"success":true}', { status: 200 })
                }
                throw new Error(`unexpected: ${method} ${url}`)
            }))

            await expect(makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
                signal: ac.signal,
            })).rejects.toMatchObject({ name: 'AbortError' })
            await new Promise((r) => setTimeout(r, 15))
            expect(calls).toContain('GET /api/model-jobs?active=1')
            expect(calls).toContain('DELETE /api/model-jobs/job%2Fspecial')
        })

        test('HTTP pre-header failure with x-model-job-status: failed claims job before throwing', async () => {
            const { calls } = setupServer({
                streamHeaders: {
                    'content-type': 'text/plain',
                    'x-model-job-id': 'job-1',
                    'x-model-job-status': 'failed',
                },
            })
            await expect(makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })).rejects.toThrow(TypeError)
            await new Promise((r) => setTimeout(r, 15))
            expect(calls.some((c) => c.url === '/api/model-jobs/job-1/claim' && c.init?.method === 'POST')).toBe(true)
        })

        test('HTTP stream ending while skipRemaining > 0 triggers reattach instead of claiming done', async () => {
            const { calls } = setupServer({
                streamChunksQueue: [
                    ['hello '],   // first attach: delivers 6 bytes, ends while running
                    ['hel'],      // second attach: replays only 3 bytes (< skipRemaining=6), ends with done (no bytes field)
                    ['hello world'], // third attach: replays all 11 bytes, delivers 'world'
                ],
                jobQueue: [
                    { status: 'running' },
                    { status: 'done' }, // no bytes field; must NOT close while skipRemaining=3
                    { status: 'done', bytes: 11 },
                ],
            })
            const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', {
                method: 'POST',
                body: '{}',
            })
            expect(await res.text()).toBe('hello world')
            expect(calls.filter((c) => c.url === '/api/model-jobs/job-1/stream')).toHaveLength(3)
        })
    })
})
