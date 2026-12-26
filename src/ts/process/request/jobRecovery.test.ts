import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { get } from 'svelte/store'

// --- module mocks -----------------------------------------------------------
//
// jobRecovery touches the app through four seams; everything else (adapter
// parsers, generationState, requestStatus) runs for real. The DB is a plain
// mutable fixture handed out by the mocked getDatabase, mirroring how
// util.test.ts stubs the database layer.

const mocks = vi.hoisted(() => ({
    db: { characters: [] as any[], inlayErrorResponse: true, showRequestStatus: true } as any,
    notifyError: vi.fn(),
    notifyInfo: vi.fn(),
    ensureChatHydrated: vi.fn(),
    saveChatToServer: vi.fn(async () => {}),
    risuEscape: vi.fn((t: string) => t),
    replacerafterRequest: new Set<(content: string, type: string) => string | Promise<string>>(),
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    forageStorage: { createAuth: async () => 'test-auth' },
}))
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db,
}))
vi.mock('src/ts/storage/chatStorage', () => ({
    ensureChatHydrated: mocks.ensureChatHydrated,
    saveChatToServer: mocks.saveChatToServer,
}))
vi.mock('src/ts/alert', () => ({
    notifyError: mocks.notifyError,
    notifyInfo: mocks.notifyInfo,
}))
vi.mock('src/ts/parser/parser.svelte', () => ({
    risuEscape: mocks.risuEscape,
}))
vi.mock('src/ts/plugins/plugins.svelte', () => ({
    pluginV2: { replacerafterRequest: mocks.replacerafterRequest },
}))

// Fresh module instances per test: recoverModelJobs is once-guarded, and the
// keyed stores (generationState / requestStatus) must not leak across tests.
async function loadModules() {
    vi.resetModules()
    const recovery = await import('./jobRecovery')
    const genState = await import('src/ts/process/generationState')
    const status = await import('src/ts/status/requestStatus')
    const pending = await import('./pendingSends')
    return { recovery, genState, status, pending }
}

// --- fixtures ---------------------------------------------------------------

function makeChat(overrides: Record<string, unknown> = {}) {
    return { id: 'chat-1', name: 'chat one', message: [] as any[], ...overrides }
}

function makeChar(chat: any) {
    return { chaId: 'cha-1', name: 'Rina', type: 'character', chatPage: 0, reloadKeys: 0, chats: [chat] }
}

function makeJob(overrides: Record<string, unknown> = {}) {
    return {
        id: 'job-1',
        chatId: 'chat-1',
        generationId: 'gen-1',
        adapterKind: 'openai-compatible',
        streaming: true,
        status: 'done',
        upstreamStatus: 200,
        ...overrides,
    }
}

function sseStream(...chunks: string[]): ReadableStream<Uint8Array> {
    const enc = new TextEncoder()
    return new ReadableStream({
        start(c) {
            for (const chunk of chunks) c.enqueue(enc.encode(chunk))
            c.close()
        },
    })
}

const OPENAI_SSE =
    'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n'
    + 'data: {"choices":[{"delta":{"content":"lo"}}]}\n\n'
    + 'data: [DONE]\n\n'

// --- fetch harness ----------------------------------------------------------

interface ServerBehavior {
    unclaimed?: any[]
    active?: any[]
    /** GET /api/pending-sends payload (default: none). */
    pendingSends?: any[]
    /** journal body per job id (string, replayed as one chunk) */
    journals?: Record<string, string>
    /** override the stream endpoint's HTTP status per job id */
    streamStatus?: Record<string, number>
    /** optional per-job stream response factory (for dropped/short/replay tests) */
    streamHandlers?: Record<string, () => Response>
    /** successive GET /api/model-jobs/:id responses (last one repeats) */
    jobStates?: Record<string, any[]>
    /** make GET /api/model-jobs/:id reject (status endpoint unreachable) */
    jobStatusUnreachable?: boolean
}

function setupServer(behavior: ServerBehavior) {
    const calls: { url: string, method: string }[] = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        const url = String(input)
        const method = init?.method ?? 'GET'
        calls.push({ url, method })
        if (url === '/api/model-jobs?unclaimed=1') {
            return new Response(JSON.stringify({ jobs: behavior.unclaimed ?? [] }), { status: 200 })
        }
        if (url === '/api/model-jobs?active=1') {
            return new Response(JSON.stringify({ jobs: behavior.active ?? [] }), { status: 200 })
        }
        if (url === '/api/pending-sends' && method === 'GET') {
            return new Response(JSON.stringify({ pendingSends: behavior.pendingSends ?? [] }), { status: 200 })
        }
        if (url.startsWith('/api/pending-sends/') && method === 'DELETE') {
            return new Response('{"success":true}', { status: 200 })
        }
        if (url.startsWith('/api/pending-sends/') && url.endsWith('/claim') && method === 'POST') {
            return new Response('{"claimed":true}', { status: 200 })
        }
        const streamMatch = url.match(/^\/api\/model-jobs\/([^/]+)\/stream$/)
        if (streamMatch) {
            const id = decodeURIComponent(streamMatch[1])
            const handler = behavior.streamHandlers?.[id]
            if (handler) return handler()
            const status = behavior.streamStatus?.[id] ?? 200
            if (status !== 200) return new Response('down', { status })
            return new Response(sseStream(behavior.journals?.[id] ?? ''), {
                status: 200,
                headers: { 'content-type': 'text/event-stream', 'x-model-job-upstream-status': '200' },
            })
        }
        const claimMatch = url.match(/^\/api\/model-jobs\/([^/]+)\/claim$/)
        if (claimMatch && method === 'POST') {
            return new Response('{"success":true}', { status: 200 })
        }
        const jobMatch = url.match(/^\/api\/model-jobs\/([^/]+)$/)
        if (jobMatch && method === 'DELETE') {
            return new Response('{"success":true}', { status: 200 })
        }
        if (jobMatch && method === 'GET') {
            if (behavior.jobStatusUnreachable) throw new TypeError('Failed to fetch')
            const id = decodeURIComponent(jobMatch[1])
            const states = behavior.jobStates?.[id]
            if (!states || states.length === 0) return new Response('{"error":"Job not found"}', { status: 404 })
            const next = states.length > 1 ? states.shift() : states[0]
            return new Response(JSON.stringify(next), { status: 200 })
        }
        throw new Error(`unexpected fetch: ${method} ${url}`)
    })
    vi.stubGlobal('fetch', fetchMock)
    const claims = () => calls.filter((c) => c.method === 'POST' && c.url.endsWith('/claim')).map((c) => c.url)
    return { calls, claims }
}

beforeEach(() => {
    mocks.db = { characters: [], inlayErrorResponse: true, showRequestStatus: true }
    mocks.notifyError.mockReset()
    mocks.notifyInfo.mockReset()
    mocks.ensureChatHydrated.mockReset()
    mocks.saveChatToServer.mockReset()
    mocks.saveChatToServer.mockResolvedValue(undefined)
})

afterEach(() => {
    vi.unstubAllGlobals()
    vi.useRealTimers()
})

// --- journal decoding -------------------------------------------------------

describe('journal decoding', () => {
    test('keeps provider finish metadata when recovering both stream and JSON jobs', async () => {
        const { recovery } = await loadModules()
        const journal = 'data: {"choices":[{"delta":{"content":"hello"}}]}\n\ndata: {"choices":[{"delta":{},"finish_reason":"length"}]}\n\n'
        expect(await recovery.decodeStreamingJournalDetailed('openai-compatible', sseStream(journal)))
            .toMatchObject({ text: 'hello', finishReason: 'length' })
        const json = '{"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"MAX_TOKENS"}]}'
        expect(recovery.decodeJsonJournalDetailed('google-gemini', json))
            .toMatchObject({ text: 'hi', finishReason: 'MAX_TOKENS' })
    })

    test('openai-compatible SSE journal accumulates deltas and stops at [DONE]', async () => {
        const { recovery } = await loadModules()
        const text = await recovery.decodeStreamingJournal('openai-compatible', sseStream(OPENAI_SSE))
        expect(text).toBe('Hello')
    })

    test('anthropic SSE journal wraps thinking deltas like a live run', async () => {
        const { recovery } = await loadModules()
        const journal =
            'event: content_block_delta\ndata: {"delta":{"type":"thinking_delta","thinking":"hmm"}}\n\n'
            + 'event: content_block_delta\ndata: {"delta":{"type":"text_delta","text":"Hi"}}\n\n'
            + 'event: message_stop\ndata: {}\n\n'
        const text = await recovery.decodeStreamingJournal('anthropic-messages', sseStream(journal))
        expect(text).toBe('<Thoughts>\nhmm\n</Thoughts>\n\nHi')
    })

    test('gemini SSE journal splits thought parts from visible text', async () => {
        const { recovery } = await loadModules()
        const journal =
            'data: {"candidates":[{"content":{"parts":[{"text":"pondering","thought":true}]}}]}\n\n'
            + 'data: {"candidates":[{"content":{"parts":[{"text":"Ga"}]}}]}\n\n'
            + 'data: {"candidates":[{"content":{"parts":[{"text":"to"}]}}]}\n\n'
        const text = await recovery.decodeStreamingJournal('google-gemini', sseStream(journal))
        expect(text).toBe('<Thoughts>\npondering\n</Thoughts>\n\nGato')
    })

    test('non-streaming JSON journals decode per kind', async () => {
        const { recovery } = await loadModules()
        expect(recovery.decodeJsonJournal(
            'openai-compatible',
            '{"choices":[{"message":{"content":"plain"}}]}',
        )).toBe('plain')
        expect(recovery.decodeJsonJournal(
            'anthropic-messages',
            '{"content":[{"type":"thinking","thinking":"deep"},{"type":"text","text":"claude says"}]}',
        )).toBe('<Thoughts>\ndeep\n</Thoughts>\n\nclaude says')
    })
})

// --- terminal job slot-in ---------------------------------------------------

describe('recoverTerminalJob', () => {
    test('done job slots exactly one char message with generationInfo, then claims', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0]).toMatchObject({
            role: 'char',
            data: 'Hello',
            saying: 'cha-1',
            chatId: 'gen-1',
            generationInfo: { generationId: 'gen-1' },
        })
        expect(typeof chat.message[0].time).toBe('number')
        expect(char.reloadKeys).toBe(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('restores model and token metadata on a recovered message', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const journal = OPENAI_SSE.replace(
            'data: [DONE]\n\n',
            'data: {"choices":[],"usage":{"prompt_tokens":999,"completion_tokens":5}}\n\ndata: [DONE]\n\n',
        )
        setupServer({ journals: { 'job-1': journal } })

        await recovery.recoverTerminalJob(makeJob({
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        }) as any)

        expect(chat.message[0].generationInfo).toEqual({
            generationId: 'gen-1',
            model: 'My Preset',
            modelId: 'provider/model-id',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        })
    })

    test('uses provider usage for old jobs without persisted token estimates', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const journal = OPENAI_SSE.replace(
            'data: [DONE]\n\n',
            'data: {"choices":[],"usage":{"prompt_tokens":999,"completion_tokens":5}}\n\ndata: [DONE]\n\n',
        )
        setupServer({ journals: { 'job-1': journal } })

        await recovery.recoverTerminalJob(makeJob({ model: 'provider/model-id' }) as any)

        expect(chat.message[0].generationInfo).toMatchObject({
            model: 'provider/model-id',
            modelId: 'provider/model-id',
            inputTokens: 999,
            outputTokens: 5,
        })
    })

    test('idempotent: a complete message with this generationId is left untouched, claim only', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hello, and then some more', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello, and then some more') // recovered 'Hello' is shorter
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('fills a partial message left by a client that died mid-stream', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hel', generationInfo: { generationId: 'gen-1' } }] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1) // filled, not duplicated
        expect(chat.message[0].data).toBe('Hello')
        expect(char.reloadKeys).toBe(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('a LIVE send owning the chat is left to the live path — no slot-in, no claim', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hel', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls, claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        genState.startGeneration('chat-1', 'gen-1', 'live')

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message[0].data).toBe('Hel')
        expect(claims()).toEqual([])
        expect(calls.some((c) => c.url.endsWith('/stream'))).toBe(false)
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        genState.endGeneration('chat-1')
    })

    test('a BACKGROUND registration on the chat does not block the slot-in', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        genState.startGeneration('chat-1', 'gen-1', 'background')

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
        genState.endGeneration('chat-1')
    })

    test('failed job with the live message already present adds no error block', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'partial', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'upstream timeout' }) as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('partial')
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('failed job writes the risuerror block into the originating chat', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hi' }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'upstream timeout' }) as any)

        expect(chat.message).toHaveLength(2)
        expect(chat.message[1].role).toBe('char')
        expect(chat.message[1].data).toBe('```risuerror\nupstream timeout\n```')
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('failed job never appends to an existing char message — always a new one', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'unrelated earlier reply' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(chat.message).toHaveLength(2)
        expect(chat.message[0].data).toBe('unrelated earlier reply') // untouched
        expect(chat.message[1]).toMatchObject({
            role: 'char',
            data: '```risuerror\nboom\n```',
            generationInfo: { generationId: 'gen-1' }, // future idempotency scans match it
        })
    })

    test('failed job with inlayErrorResponse off falls back to a toast naming the character', async () => {
        const { recovery } = await loadModules()
        mocks.db.inlayErrorResponse = false
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(chat.message).toHaveLength(0)
        expect(mocks.notifyError).toHaveBeenCalledTimes(1)
        expect(String(mocks.notifyError.mock.calls[0][0])).toContain('Rina')
    })

    test('a continue-restamped message still matches its original job via message chatId', async () => {
        const { recovery } = await loadModules()
        // Mid-stream death left this g1 message; a later continue restamped
        // generationInfo to g2, but the message-level chatId keeps g1.
        const chat = makeChat({ message: [
            { role: 'user', data: 'hi' },
            { role: 'char', data: 'partial reply plus continue partial', chatId: 'gen-1', generationInfo: { generationId: 'gen-2' } },
        ] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any) // job carries gen-1

        expect(chat.message).toHaveLength(2) // matched → fill path, NOT a duplicate insert
        expect(chat.message[1].data).toBe('partial reply plus continue partial') // longer text kept
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each(['done', 'failed'])('keeps an archived %s job until the chat is active again', async (status) => {
        const { recovery } = await loadModules()
        mocks.db.nodeOnlyArchivedCharacters = [{ chaId: 'c1', chatIds: ['chat-1'] }]
        const { claims } = setupServer({ unclaimed: [makeJob({ status })], journals: { 'job-1': OPENAI_SSE } })
        await recovery.recoverModelJobs()
        expect(claims()).toEqual([])
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()

        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        mocks.db.nodeOnlyArchivedCharacters = []
        const flush = vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true)
        await recovery.recoverActivatedChats([makeChat({ id: 'other' })] as any, flush)
        expect(flush).not.toHaveBeenCalled()
        await recovery.recoverActivatedChats([chat] as any, flush)
        expect(claims()).toEqual([])
        await recovery.recoverActivatedChats([chat] as any, flush)
        await recovery.recoverActivatedChats([chat] as any, flush)
        expect(chat.message).toHaveLength(1)
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('missing chat claims and skips without touching anything', async () => {
        const { recovery } = await loadModules()
        mocks.db.characters = [makeChar(makeChat({ id: 'other-chat' }))]
        const { claims } = setupServer({})

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(mocks.db.characters[0].chats[0].message).toHaveLength(0)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('done job whose journal decode fails becomes a risuerror, not a message', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': 'data: {not json\n\n' } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toContain('```risuerror')
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })
})

// --- persistence of the slot-in ---------------------------------------------
//
// The save loop only tracks the chat on screen, so a slot-in into any other
// chat is memory-only unless recovery saves it itself (field bug 2026-07-29:
// recovered text rendered on return and vanished on reload).

describe('recovered chat is persisted', () => {
    test('an inserted message is saved to the server before the job is claimed', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect(mocks.saveChatToServer).toHaveBeenCalledWith('cha-1', 0, 'chat-1', chat)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('a filled partial message is saved too', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hel', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect((mocks.saveChatToServer.mock.calls[0] as any)[3].message[0].data).toBe('Hello')
    })

    test('an error block inserted into the chat is saved', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hi' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
    })

    test('a chat already carrying this job\'s message is saved anyway (an earlier save may have failed)', async () => {
        const { recovery } = await loadModules()
        // Complete message already present → left untouched (idempotency), but
        // it may be the memory-only leftover of a failed save.
        const chat = makeChat({ message: [{ role: 'char', data: 'Hello, and then some more', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message[0].data).toBe('Hello, and then some more') // untouched
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('a chat with nothing written for this job is not saved', async () => {
        const { recovery } = await loadModules()
        mocks.db.characters = [makeChar(makeChat({ id: 'other-chat' }))] // job's chat is gone
        setupServer({})

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
    })

    test('the toast-only failure branch touches no chat, so it does not save', async () => {
        const { recovery } = await loadModules()
        mocks.db.inlayErrorResponse = false
        mocks.db.characters = [makeChar(makeChat())]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
    })

    test('a failed save leaves the job UNCLAIMED so the next boot retries', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        mocks.saveChatToServer.mockRejectedValue(new Error('saveChatContent error: 507'))
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1) // memory write stands
        expect(claims()).toEqual([])         // but the job stays recoverable
    })

    test('a retry after a failed save fills instead of duplicating, and claims once saved', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        mocks.saveChatToServer.mockRejectedValueOnce(new Error('saveChatContent error: 507'))
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any) // save fails, no claim
        await recovery.recoverTerminalJob(makeJob() as any) // tab return: same job again

        expect(chat.message).toHaveLength(1) // matched on generationId → fill, no duplicate
        expect(chat.message[0].data).toBe('Hello')
        // The retry re-saves even though the fill was a no-op — otherwise the
        // text the first pass failed to save would be claimed away.
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })
})

// --- discovery --------------------------------------------------------------

describe('recoverModelJobs', () => {
    test('one failing job does not stop the rest', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const jobBroken = makeJob({ id: 'job-broken' })
        const jobOk = makeJob({ id: 'job-ok', generationId: 'gen-ok' })
        setupServer({
            unclaimed: [jobBroken, jobOk],
            journals: { 'job-ok': OPENAI_SSE },
            streamStatus: { 'job-broken': 500 }, // journal unreachable → job left unclaimed
        })

        await recovery.recoverModelJobs()

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].generationInfo.generationId).toBe('gen-ok')
    })

    test('re-runs on a later trigger without duplicating the recovered message', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        // The server still lists it as unclaimed (e.g. the claim never landed),
        // so the second pass sees the same job again.
        const { calls } = setupServer({ unclaimed: [makeJob()], journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverModelJobs()
        const callCount = calls.length
        await recovery.recoverModelJobs()

        expect(calls.length).toBeGreaterThan(callCount) // ran again, not once-guarded
        expect(chat.message).toHaveLength(1)            // filled, never duplicated
        expect(chat.message[0].data).toBe('Hello')
    })

    test('concurrent callers collapse onto one in-flight pass', async () => {
        const { recovery } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        const { calls } = setupServer({ unclaimed: [], active: [] })

        await Promise.all([recovery.recoverModelJobs(), recovery.recoverModelJobs()])

        expect(calls.filter((c) => c.url === '/api/model-jobs?unclaimed=1')).toHaveLength(1)
    })

    test('unreachable job API is a silent no-op', async () => {
        const { recovery } = await loadModules()
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch') }))
        await expect(recovery.recoverModelJobs()).resolves.toBeUndefined()
    })

    test('a failed pass retries with backoff and recovers once the network is back', async () => {
        // The field failure this covers: visibilitychange fires the moment the
        // tab resumes, but the radio needs a few more seconds — the pass dies
        // on an unreachable job API and, without a retry, the finished job
        // sits unclaimed until the NEXT return.
        vi.useFakeTimers()
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch') }))
        await recovery.recoverModelJobs()
        expect(chat.message).toHaveLength(0)

        // Network is back before the first retry fires.
        setupServer({ unclaimed: [makeJob()], active: [], journals: { 'job-1': OPENAI_SSE } })
        await vi.advanceTimersByTimeAsync(3000)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello')
    })

    test('a swallowed per-job failure still schedules a retry (list ok, journal down)', async () => {
        // The list fetch can succeed while the journal read dies (network came
        // back mid-pass). The per-job catch keeps the pass alive, but the
        // failure must still count against the retry budget — otherwise the
        // job sits unclaimed until the next return.
        vi.useFakeTimers()
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const behavior: ServerBehavior = {
            unclaimed: [makeJob()],
            active: [],
            journals: { 'job-1': OPENAI_SSE },
            streamStatus: { 'job-1': 503 },
        }
        setupServer(behavior)
        await recovery.recoverModelJobs()
        expect(chat.message).toHaveLength(0)

        delete behavior.streamStatus!['job-1'] // journal reachable again
        await vi.advanceTimersByTimeAsync(3000)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello')
    })

    test('discovery retries are bounded, not an open-ended poll', async () => {
        vi.useFakeTimers()
        const { recovery } = await loadModules()
        const failing = vi.fn(async (..._args: unknown[]) => { throw new TypeError('Failed to fetch') })
        vi.stubGlobal('fetch', failing)
        await recovery.recoverModelJobs()
        await vi.advanceTimersByTimeAsync(60 * 60 * 1000)
        // Initial pass + 3 bounded retries, each listing the unclaimed jobs once.
        const passes = failing.mock.calls.filter((c) => String(c[0]) === '/api/model-jobs?unclaimed=1')
        expect(passes).toHaveLength(4)
    })
})

// --- pending sends ----------------------------------------------------------

describe('pending-send evaluation', () => {
    // createdAt defaults past the min-age gate so scenarios evaluate.
    const record = (over: Record<string, unknown> = {}) =>
        ({ chatId: 'chat-1', generationId: 'gen-1', createdAt: Date.now() - 10 * 60 * 1000, ...over }) as any

    test('flags a chat whose send died pre-response (last message is the user turn)', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})

        await recovery.evaluatePendingSend(record(), new Set())

        expect(get(pending.resumableSends).has('chat-1')).toBe(true)
        // The record survives until the resume path CLAIMS it — a reload must
        // not evaporate the resume.
        expect(calls.some((c) => c.url === '/api/pending-sends/chat-1' && c.method === 'DELETE')).toBe(false)
    })

    test('a record younger than the min age is left alone (send may still be running)', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})

        await recovery.evaluatePendingSend(record({ createdAt: Date.now() - 30_000 }), new Set())

        expect(get(pending.resumableSends).size).toBe(0)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
    })

    test('a LIVE generation on the chat means the record protects an in-flight send — untouched', async () => {
        const { recovery, pending, genState } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})
        genState.startGeneration('chat-1', 'gen-1', 'live')

        await recovery.evaluatePendingSend(record(), new Set())

        expect(get(pending.resumableSends).size).toBe(0)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
        genState.endGeneration('chat-1')
    })

    test('a send whose message landed (matching generationId) is concluded — no flag', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [
            { role: 'user', data: 'hello?' },
            { role: 'char', data: 'answer', generationInfo: { generationId: 'gen-1' } },
        ] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.evaluatePendingSend(record(), new Set())
        expect(get(pending.resumableSends).size).toBe(0)
    })

    test('concluded records are cleared server-side', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [
            { role: 'user', data: 'hello?' },
            { role: 'char', data: 'answer', generationInfo: { generationId: 'gen-1' } },
        ] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})

        await recovery.evaluatePendingSend(record(), new Set())
        // clear goes through the per-chat op chain (async) — wait for it
        await vi.waitFor(() => {
            expect(calls.some((c) => c.url === '/api/pending-sends/chat-1' && c.method === 'DELETE')).toBe(true)
        })
    })

    test('a chat with a live/unclaimed job is left to job recovery — no flag', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.evaluatePendingSend(record(), new Set(['chat-1']))
        expect(get(pending.resumableSends).size).toBe(0)
    })

    test('anything after the user turn (reply, error block) means concluded — no flag', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [
            { role: 'user', data: 'hello?' },
            { role: 'char', data: '```risuerror\nboom\n```' }, // no generationInfo
        ] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.evaluatePendingSend(record(), new Set())
        expect(get(pending.resumableSends).size).toBe(0)
    })

    test('defers a pending send in an archived chat until activation', async () => {
        const { recovery, pending } = await loadModules()
        mocks.db.nodeOnlyArchivedCharacters = [{ chatIds: ['chat-1'] }]
        const { calls } = setupServer({})
        await recovery.evaluatePendingSend(record(), new Set())
        expect(get(pending.resumableSends).size).toBe(0)
        mocks.db.characters = [makeChar(makeChat({ message: [{ role: 'user', data: 'hello?' }] }))]
        mocks.db.nodeOnlyArchivedCharacters = []
        await recovery.evaluatePendingSend(record(), new Set())
        expect(get(pending.resumableSends).has('chat-1')).toBe(true)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
    })

    test('missing chat clears silently', async () => {
        const { recovery, pending } = await loadModules()
        mocks.db.characters = []
        const { calls } = setupServer({})

        await recovery.evaluatePendingSend(record(), new Set())
        expect(get(pending.resumableSends).size).toBe(0)
        await vi.waitFor(() => {
            expect(calls.some((c) => c.url === '/api/pending-sends/chat-1' && c.method === 'DELETE')).toBe(true)
        })
    })

    test('discovery evaluates pending sends after job passes and notifies once', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({ pendingSends: [record()] })

        await recovery.recoverModelJobs()

        expect(get(pending.resumableSends).has('chat-1')).toBe(true)
        expect(mocks.notifyInfo).toHaveBeenCalledTimes(1)
        expect(String(mocks.notifyInfo.mock.calls[0][0])).toContain('Rina') // names the chat

        // Second discovery (tab return): flag still unconsumed, record still
        // listed — but the user already saw the notice. No re-toast.
        await recovery.recoverModelJobs()
        expect(mocks.notifyInfo).toHaveBeenCalledTimes(1)
    })

    test('a pending send whose chat has an ACTIVE job attaches instead of flagging', async () => {
        vi.useFakeTimers()
        const { recovery, pending, genState } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({
            active: [makeJob({ status: 'running' })],
            pendingSends: [record()],
        })

        await recovery.recoverModelJobs()

        expect(get(pending.resumableSends).size).toBe(0)          // job recovery owns it
        expect(genState.isChatGenerating('chat-1')).toBe(true)    // reattached as background
        vi.useRealTimers()
    })
})

// --- running jobs -----------------------------------------------------------

describe('attachRunningJob', () => {
    test('holds the send guard, shows a background status, and slots in on poll completion', async () => {
        vi.useFakeTimers()
        const { recovery, genState, status } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({
            journals: { 'job-1': OPENAI_SSE },
            jobStates: { 'job-1': [makeJob({ status: 'running' }), makeJob({ status: 'done' })] },
        })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        // Guard held + background status published immediately.
        expect(genState.isChatGenerating('chat-1')).toBe(true)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('background')

        // First poll: still running.
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)
        expect(genState.isChatGenerating('chat-1')).toBe(true)

        // Second poll: done → slot-in, guard released, status terminal.
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_MAX_MS)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello')
        expect(genState.isChatGenerating('chat-1')).toBe(false)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('done')
        status.stopStatusTimer()
    })

    test('a second attach of the same job does not start a second poll loop', async () => {
        vi.useFakeTimers()
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({
            journals: { 'job-1': OPENAI_SSE },
            jobStates: { 'job-1': [makeJob({ status: 'done' })] },
        })

        // Two returns to the tab in a row → discovery runs twice on one job.
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)
        expect(chat.message).toHaveLength(1) // one poll loop → one slot-in
        expect(genState.isChatGenerating('chat-1')).toBe(false)
    })

    test('skips a chat whose LIVE send still owns the generation', async () => {
        vi.useFakeTimers()
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({ jobStates: { 'job-1': [makeJob({ status: 'done' })] } })

        // Returning to the tab mid-generation: the live send is still streaming.
        genState.startGeneration('chat-1', 'gen-1', 'live')
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)
        // The live generation keeps its guard; no background takeover, no slot-in.
        expect(genState.isChatGenerating('chat-1')).toBe(true)
        expect(get(genState.generationStates).get('chat-1')?.kind).toBe('live')
        expect(chat.message).toHaveLength(0)
    })

    test('a 404 during polling (job aborted elsewhere) releases the guard as aborted', async () => {
        vi.useFakeTimers()
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        setupServer({}) // no jobStates → GET /:id replies 404

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)

        expect(genState.isChatGenerating('chat-1')).toBe(false)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('aborted')
        status.stopStatusTimer()
    })

    test('registers as background: doingChat stays false and endAllGenerations preserves the guard', async () => {
        vi.useFakeTimers()
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        setupServer({ jobStates: { 'job-1': [makeJob({ status: 'running' })] } })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        expect(genState.isChatGenerating('chat-1')).toBe(true)
        expect(get(genState.generationStates).get('chat-1')?.kind).toBe('background')
        expect(get(genState.doingChat)).toBe(false) // must not lock the global send UI
        genState.endAllGenerations() // DevTool/multisend cleanup writes
        expect(genState.isChatGenerating('chat-1')).toBe(true) // guard survives
        status.stopStatusTimer()
    })

    test('Stop on a reattached job DELETEs it and releases guard + status', async () => {
        vi.useFakeTimers()
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        const { calls } = setupServer({ jobStates: { 'job-1': [makeJob({ status: 'running' })] } })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        expect(genState.abortGeneration('chat-1')).toBe(true)
        await vi.advanceTimersByTimeAsync(0) // flush the fire-and-forget DELETE

        expect(calls.some((c) => c.method === 'DELETE' && c.url === '/api/model-jobs/job-1')).toBe(true)
        expect(genState.isChatGenerating('chat-1')).toBe(false)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('aborted')

        // Poll loop stopped: no further status GETs after the next interval.
        const getsBefore = calls.filter((c) => c.method === 'GET' && c.url === '/api/model-jobs/job-1').length
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_MAX_MS * 2)
        const getsAfter = calls.filter((c) => c.method === 'GET' && c.url === '/api/model-jobs/job-1').length
        expect(getsAfter).toBe(getsBefore)
        status.stopStatusTimer()
    })

    test('poll deadline with the status endpoint unreachable gives up silently', async () => {
        vi.useFakeTimers()
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        const { claims } = setupServer({ jobStatusUnreachable: true })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_DEADLINE_MS + recovery.JOB_POLL_MAX_MS * 2)

        expect(genState.isChatGenerating('chat-1')).toBe(false)          // guard released
        expect(get(status.requestStatuses).has('gen-1')).toBe(false)     // entry dismissed, no failure toast
        expect(claims()).toEqual([])                                      // not claimed → next boot recovers
        status.stopStatusTimer()
    })

    test('encodes job.id across stream, claim, status poll, and abort DELETE URLs', async () => {
        vi.useFakeTimers()
        const { recovery, genState, status } = await loadModules()
        const specialJobId = 'job/with?special#chars'
        const encoded = encodeURIComponent(specialJobId)

        // Poll -> done -> stream -> claim
        const chat1 = makeChat({ id: 'chat-1' })
        mocks.db.characters = [makeChar(chat1)]
        const server1 = setupServer({
            journals: { [specialJobId]: OPENAI_SSE },
            jobStates: { [specialJobId]: [makeJob({ id: specialJobId, status: 'done' })] },
        })
        recovery.attachRunningJob(makeJob({ id: specialJobId, status: 'running' }) as any)
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)

        expect(chat1.message).toHaveLength(1)
        expect(server1.calls.some((c) => c.method === 'GET' && c.url === `/api/model-jobs/${encoded}`)).toBe(true)
        expect(server1.calls.some((c) => c.method === 'GET' && c.url === `/api/model-jobs/${encoded}/stream`)).toBe(true)
        expect(server1.calls.some((c) => c.method === 'POST' && c.url === `/api/model-jobs/${encoded}/claim`)).toBe(true)
        expect(server1.calls.some((c) => c.url.includes(specialJobId))).toBe(false)

        // Abort -> DELETE
        const specialAbortJobId = 'job/abort?special#chars'
        const encodedAbort = encodeURIComponent(specialAbortJobId)
        const server2 = setupServer({
            jobStates: { [specialAbortJobId]: [makeJob({ id: specialAbortJobId, status: 'running' })] },
        })
        recovery.attachRunningJob(makeJob({ id: specialAbortJobId, status: 'running' }) as any)
        expect(genState.abortGeneration('chat-1')).toBe(true)
        await vi.advanceTimersByTimeAsync(0)

        expect(server2.calls.some((c) => c.method === 'DELETE' && c.url === `/api/model-jobs/${encodedAbort}`)).toBe(true)
        expect(server2.calls.some((c) => c.url.includes(specialAbortJobId))).toBe(false)
        status.stopStatusTimer()
    })
})

describe('recoverTerminalJob concurrency and rebase safety', () => {
    afterEach(() => {
        mocks.risuEscape.mockClear().mockImplementation((t: string) => t)
        mocks.replacerafterRequest.clear()
        mocks.saveChatToServer.mockClear().mockResolvedValue(undefined)
    })

    test('rechecks the archive after an async response plugin', async () => {
        const { recovery } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        mocks.replacerafterRequest.add(async (text: string) => {
            mocks.db.characters = []
            mocks.db.nodeOnlyArchivedCharacters = [{ chatIds: ['chat-1'] }]
            return text
        })
        const journal = JSON.stringify({ choices: [{ message: { content: 'Hi' } }] })
        const { claims } = setupServer({ journals: { 'job-1': journal } })
        await recovery.recoverTerminalJob(makeJob({ streaming: false }) as any)
        expect(claims()).toEqual([])
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
    })

    test('deduplicates concurrent recoverTerminalJob calls for the same job id', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        const after = vi.fn(async (text: string) => text + ' [after]')
        mocks.replacerafterRequest.add(after)

        await Promise.all([
            recovery.recoverTerminalJob(makeJob({ streaming: true, decoupledStreaming: true }) as any),
            recovery.recoverTerminalJob(makeJob({ streaming: true, decoupledStreaming: true }) as any),
        ])

        expect(chat.message).toHaveLength(1)
        expect(after).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('applies risuEscape before afterRequest on non-streaming and decoupled-streaming jobs', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const order: string[] = []
        mocks.risuEscape.mockImplementation((t: string) => { order.push('escape'); return `esc(${t})` })
        mocks.replacerafterRequest.add(async (t: string, type: string) => {
            order.push(`after:${type}`)
            return `${t}!`
        })
        setupServer({
            journals: {
                'job-1': JSON.stringify({ choices: [{ message: { content: 'hello' } }] }),
                'job-2': OPENAI_SSE,
            },
        })

        await recovery.recoverTerminalJob(makeJob({ streaming: false, escapeOutput: true }) as any)
        expect(chat.message[0].data).toBe('esc(hello)!')
        expect(order).toEqual(['escape', 'after:model'])

        await recovery.recoverTerminalJob(makeJob({ id: 'job-2', generationId: 'gen-2', streaming: true, decoupledStreaming: true, escapeOutput: false }) as any)
        expect(chat.message[1].data).toBe('Hello!')
    })

    test('normal streaming jobs do not run afterRequest and legacy rows fall back to char.escapeOutput', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        const char = { ...makeChar(chat), escapeOutput: true }
        mocks.db.characters = [char]
        const after = vi.fn((t: string) => `${t}-after`)
        mocks.replacerafterRequest.add(after)
        mocks.risuEscape.mockImplementation((t: string) => `esc(${t})`)
        setupServer({
            journals: {
                'job-stream': OPENAI_SSE,
                'job-legacy': JSON.stringify({ choices: [{ message: { content: 'raw' } }] }),
                'job-explicit-false': JSON.stringify({ choices: [{ message: { content: 'plain' } }] }),
            },
        })

        await recovery.recoverTerminalJob(makeJob({ id: 'job-stream', generationId: 'g-s', streaming: true, decoupledStreaming: false }) as any)
        expect(after).not.toHaveBeenCalled()
        expect(chat.message[0].data).toBe('Hello')

        await recovery.recoverTerminalJob(makeJob({ id: 'job-legacy', generationId: 'g-l', streaming: false, escapeOutput: undefined }) as any)
        expect(chat.message[1].data).toBe('esc(raw)-after')

        await recovery.recoverTerminalJob(makeJob({ id: 'job-explicit-false', generationId: 'g-f', streaming: false, escapeOutput: false }) as any)
        expect(chat.message[2].data).toBe('plain-after')
    })

    test('preserves raw/escaped text when afterRequest throws or returns non-string', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        mocks.risuEscape.mockImplementation((t: string) => `esc(${t})`)
        mocks.replacerafterRequest.add(() => { throw new Error('boom') })
        mocks.replacerafterRequest.add((() => undefined) as any)
        mocks.replacerafterRequest.add((t: string) => `${t}:ok`)
        const { claims } = setupServer({
            journals: { 'job-1': JSON.stringify({ choices: [{ message: { content: 'hi' } }] }) },
        })

        await recovery.recoverTerminalJob(makeJob({ streaming: false, escapeOutput: true }) as any)
        expect(chat.message[0].data).toBe('esc(hi):ok')
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('does not re-run afterRequest or overwrite shortened existing message on retry or lost claim', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const after = vi.fn((t: string) => t.slice(0, 2))
        mocks.replacerafterRequest.add(after)
        const { claims } = setupServer({
            journals: { 'job-1': JSON.stringify({ choices: [{ message: { content: 'abcdef' } }] }) },
        })

        mocks.saveChatToServer.mockRejectedValueOnce(new Error('offline'))
        await recovery.recoverTerminalJob(makeJob({ streaming: false }) as any)
        expect(chat.message[0].data).toBe('ab')
        expect(after).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual([])

        await recovery.recoverTerminalJob(makeJob({ streaming: false }) as any)
        expect(chat.message[0].data).toBe('ab')
        expect(after).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('URL-encodes job.id with special path characters in stream, claim, poll GET, and abort DELETE', async () => {
        const specialId = 'job/1?a=b#c'
        const encoded = encodeURIComponent(specialId)
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { calls, claims } = setupServer({
            journals: { [specialId]: OPENAI_SSE },
        })

        await recovery.recoverTerminalJob(makeJob({ id: specialId }) as any)
        expect(calls).toContainEqual({ url: `/api/model-jobs/${encoded}/stream`, method: 'GET' })
        expect(claims()).toEqual([`/api/model-jobs/${encoded}/claim`])

        vi.useFakeTimers()
        const pollId = 'job/2?x=1#y'
        const encodedPollId = encodeURIComponent(pollId)
        const pollServer = setupServer({
            jobStates: { [pollId]: [{ id: pollId, status: 'running' }] },
        })
        recovery.attachRunningJob(makeJob({ id: pollId, status: 'running', generationId: 'gen-poll' }) as any)
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS)
        expect(pollServer.calls).toContainEqual({ url: `/api/model-jobs/${encodedPollId}`, method: 'GET' })

        genState.abortGeneration(genState.chatGenKey('chat-1'))
        await vi.advanceTimersByTimeAsync(0)
        expect(pollServer.calls).toContainEqual({ url: `/api/model-jobs/${encodedPollId}`, method: 'DELETE' })
    })
})

describe('recoverTerminalJob continuation recovery', () => {
    const OPENAI_JSON_HELLO = JSON.stringify({ choices: [{ message: { content: 'Hello' } }] })

    afterEach(() => {
        mocks.risuEscape.mockClear().mockImplementation((t: string) => t)
        mocks.replacerafterRequest.clear()
        mocks.saveChatToServer.mockClear().mockResolvedValue(undefined)
    })

    function makeContinuationMessage(data: string, overrides: Record<string, unknown> = {}, contOverrides: Record<string, unknown> = {}) {
        return {
            role: 'char',
            data,
            chatId: 'gen-1',
            generationInfo: {
                generationId: 'gen-2',
                continuation: {
                    generationId: 'gen-2',
                    baseText: 'Hi: ',
                    applied: false,
                    ...contOverrides,
                },
            },
            ...overrides,
        }
    }

    test.each([
        { mode: 'JSON', job: { streaming: false, decoupledStreaming: false }, journal: OPENAI_JSON_HELLO },
        { mode: 'decoupled streaming', job: { streaming: true, decoupledStreaming: true }, journal: OPENAI_SSE },
        { mode: 'ordinary streaming', job: { streaming: true, decoupledStreaming: false }, journal: OPENAI_SSE },
    ])('$mode continuation with prefix "Hi: " and journal "Hello" produces "Hi: Hello" and claims once', async ({ job, journal }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const { claims } = setupServer({ journals: { 'job-cont': journal } })

        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            ...job,
        }) as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(true)
        expect(char.reloadKeys).toBe(1)
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-cont/claim'])
    })

    test.each([
        { mode: 'JSON', job: { streaming: false, decoupledStreaming: false }, journal: OPENAI_JSON_HELLO },
        { mode: 'decoupled streaming', job: { streaming: true, decoupledStreaming: true }, journal: OPENAI_SSE },
        { mode: 'ordinary streaming', job: { streaming: true, decoupledStreaming: false }, journal: OPENAI_SSE },
    ])('$mode second recovery pass is idempotent and leaves a single "Hi: Hello" copy', async ({ job, journal }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const after = vi.fn((t: string) => t)
        mocks.replacerafterRequest.add(after)
        setupServer({ journals: { 'job-cont': journal } })
        const record = makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            ...job,
        }) as any

        await recovery.recoverTerminalJob(record)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(char.reloadKeys).toBe(1)

        await recovery.recoverTerminalJob(record)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(true)
        expect(char.reloadKeys).toBe(1)
        if (!job.streaming || job.decoupledStreaming) {
            expect(after).toHaveBeenCalledTimes(1)
        }
    })

    test('JSON and decoupled continuations apply risuEscape and afterRequest to the suffix only', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({
            message: [
                makeContinuationMessage('Hi: '),
                makeContinuationMessage('Yo: ', { chatId: 'gen-3', generationInfo: { generationId: 'gen-4', continuation: { generationId: 'gen-4', baseText: 'Yo: ', applied: false } } }),
            ],
        })
        mocks.db.characters = [makeChar(chat)]
        mocks.risuEscape.mockImplementation((t: string) => `[esc:${t}]`)
        mocks.replacerafterRequest.add(async (t: string) => `${t}!`)
        setupServer({
            journals: {
                'job-json': OPENAI_JSON_HELLO,
                'job-decoupled': OPENAI_SSE,
            },
        })

        await recovery.recoverTerminalJob(makeJob({ id: 'job-json', generationId: 'gen-2', isContinue: true, streaming: false, escapeOutput: true }) as any)
        await recovery.recoverTerminalJob(makeJob({ id: 'job-decoupled', generationId: 'gen-4', isContinue: true, streaming: true, decoupledStreaming: true, escapeOutput: false }) as any)

        expect(chat.message[0].data).toBe('Hi: [esc:Hello]!')
        expect(chat.message[1].data).toBe('Yo: Hello!')
    })

    test('ordinary streaming fills a partial continuation prefix without dropping starting text', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: Hel')] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-cont': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            streaming: true,
            decoupledStreaming: false,
        }) as any)

        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(true)
        expect(claims()).toEqual(['/api/model-jobs/job-cont/claim'])
    })

    test.each([
        { mode: 'JSON', job: { streaming: false, decoupledStreaming: false }, journal: OPENAI_JSON_HELLO },
        { mode: 'decoupled streaming', job: { streaming: true, decoupledStreaming: true }, journal: OPENAI_SSE },
        { mode: 'ordinary streaming', job: { streaming: true, decoupledStreaming: false }, journal: OPENAI_SSE },
    ])('$mode ambiguous legacy continuation without boundary metadata defers claim without mutating', async ({ job, journal }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({
            message: [{ role: 'char', data: 'Hi: ', chatId: 'gen-1', generationInfo: { generationId: 'gen-2' } }],
        })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-cont': journal } })
        const after = vi.fn((t: string) => `${t}!`)
        mocks.replacerafterRequest.add(after)

        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            ...job,
        }) as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: ')
        expect(after).not.toHaveBeenCalled()
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])
    })

    test.each([
        { mode: 'JSON', job: { streaming: false, decoupledStreaming: false }, journal: OPENAI_JSON_HELLO },
        { mode: 'decoupled streaming', job: { streaming: true, decoupledStreaming: true }, journal: OPENAI_SSE },
        { mode: 'ordinary streaming', job: { streaming: true, decoupledStreaming: false }, journal: OPENAI_SSE },
    ])('$mode continuation with mismatched unapplied text defers claim without overwriting', async ({ job, journal }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: user changed this')] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-cont': journal } })
        const after = vi.fn((t: string) => `${t}!`)
        mocks.replacerafterRequest.add(after)

        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            ...job,
        }) as any)

        expect(chat.message[0].data).toBe('Hi: user changed this')
        expect(after).not.toHaveBeenCalled()
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])
    })

    test('isContinue job with missing target message defers claim instead of inserting orphan message', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hi: ', chatId: 'gen-1', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-cont': OPENAI_JSON_HELLO } })

        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            streaming: false,
        }) as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: ')
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])
    })

    test.each([
        { mode: 'JSON', job: { streaming: false, decoupledStreaming: false }, journal: OPENAI_JSON_HELLO },
        { mode: 'decoupled streaming', job: { streaming: true, decoupledStreaming: true }, journal: OPENAI_SSE },
        { mode: 'ordinary streaming', job: { streaming: true, decoupledStreaming: false }, journal: OPENAI_SSE },
    ])('$mode retry after failed save preserves user later edits (even if shortened to baseText or shorter than suffix)', async ({ job, journal }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        mocks.db.characters = [makeChar(chat)]
        const after = vi.fn((t: string) => t)
        mocks.replacerafterRequest.add(after)
        const { claims } = setupServer({ journals: { 'job-cont': journal } })

        mocks.saveChatToServer.mockRejectedValueOnce(new Error('offline'))
        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            ...job,
        }) as any)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(claims()).toEqual([])

        // User edits message after the first recovery pass wrote 'Hi: Hello',
        // even shortening it back to the original prefix 'Hi: '.
        chat.message[0].data = 'Hi: '
        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            ...job,
        }) as any)

        expect(chat.message[0].data).toBe('Hi: ')
        if (!job.streaming || job.decoupledStreaming) {
            expect(after).toHaveBeenCalledTimes(1)
        }
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect(claims()).toEqual(['/api/model-jobs/job-cont/claim'])
    })

    test('JSON continuation edited during async afterRequest defers claim and preserves user edit', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        mocks.db.characters = [makeChar(chat)]
        mocks.replacerafterRequest.add(async (t: string) => {
            chat.message[0].data = 'Hi: edited mid-plugin'
            return `${t}!`
        })
        const { claims } = setupServer({ journals: { 'job-cont': OPENAI_JSON_HELLO } })

        await recovery.recoverTerminalJob(makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            streaming: false,
        }) as any)

        expect(chat.message[0].data).toBe('Hi: edited mid-plugin')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(false)
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])
    })

    const OPENAI_SSE_FIRST_EVENT = 'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n'
    const byteLen = (s: string) => new TextEncoder().encode(s).byteLength

    function droppedStream(partial: string, error: Error = new TypeError('connection dropped')): ReadableStream<Uint8Array> {
        const enc = new TextEncoder()
        return new ReadableStream({
            start(controller) {
                controller.enqueue(enc.encode(partial))
                controller.error(error)
            },
        })
    }

    test.each([
        { mode: 'JSON', job: { streaming: false, decoupledStreaming: false }, partial: '{"choices":[{"message":{"con', full: OPENAI_JSON_HELLO, contentType: 'application/json' },
        { mode: 'decoupled streaming', job: { streaming: true, decoupledStreaming: true }, partial: OPENAI_SSE_FIRST_EVENT, full: OPENAI_SSE, contentType: 'text/event-stream' },
        { mode: 'ordinary streaming', job: { streaming: true, decoupledStreaming: false }, partial: OPENAI_SSE_FIRST_EVENT, full: OPENAI_SSE, contentType: 'text/event-stream' },
    ])('$mode dropped HTTP 200 body defers mutation and claim until complete replay', async ({ job, partial, full, contentType }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const after = vi.fn((t: string) => t)
        mocks.replacerafterRequest.add(after)
        let attempt = 0
        const { claims } = setupServer({
            streamHandlers: {
                'job-cont': () => {
                    attempt += 1
                    const body = attempt === 1 ? droppedStream(partial) : sseStream(full)
                    return new Response(body, {
                        status: 200,
                        headers: { 'content-type': contentType, 'x-model-job-upstream-status': '200' },
                    })
                },
            },
        })
        const record = makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            bytes: byteLen(full),
            ...job,
        }) as any

        await expect(recovery.recoverTerminalJob(record)).rejects.toThrow('connection dropped')
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: ')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(false)
        expect(char.reloadKeys).toBe(0)
        expect(after).not.toHaveBeenCalled()
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])

        await recovery.recoverTerminalJob(record)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(true)
        expect(char.reloadKeys).toBe(1)
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-cont/claim'])
    })

    test.each([
        { mode: 'decoupled streaming', job: { streaming: true, decoupledStreaming: true } },
        { mode: 'ordinary streaming', job: { streaming: true, decoupledStreaming: false } },
    ])('$mode clean EOF after partial SSE event shorter than job.bytes defers mutation and claim until replay', async ({ job }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const after = vi.fn((t: string) => t)
        mocks.replacerafterRequest.add(after)
        const fullBytes = byteLen(OPENAI_SSE)
        expect(byteLen(OPENAI_SSE_FIRST_EVENT)).toBeLessThan(fullBytes)
        let attempt = 0
        const { claims } = setupServer({
            streamHandlers: {
                'job-cont': () => {
                    attempt += 1
                    const body = attempt === 1 ? sseStream(OPENAI_SSE_FIRST_EVENT) : sseStream(OPENAI_SSE)
                    return new Response(body, {
                        status: 200,
                        headers: { 'content-type': 'text/event-stream', 'x-model-job-upstream-status': '200' },
                    })
                },
            },
        })
        const record = makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            bytes: fullBytes,
            ...job,
        }) as any

        await expect(recovery.recoverTerminalJob(record)).rejects.toThrow('incomplete')
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: ')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(false)
        expect(char.reloadKeys).toBe(0)
        expect(after).not.toHaveBeenCalled()
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])

        await recovery.recoverTerminalJob(record)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(true)
        expect(char.reloadKeys).toBe(1)
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-cont/claim'])
    })

    test.each([
        { label: 'job.bytes', withJobBytes: true, withContentLength: false },
        { label: 'Content-Length header', withJobBytes: false, withContentLength: true },
    ])('truncated JSON body shorter than $label defers mutation and claim until complete replay', async ({ withJobBytes, withContentLength }) => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const after = vi.fn((t: string) => t)
        mocks.replacerafterRequest.add(after)
        const truncated = OPENAI_JSON_HELLO.slice(0, 18)
        const fullBytes = byteLen(OPENAI_JSON_HELLO)
        expect(byteLen(truncated)).toBeLessThan(fullBytes)
        let attempt = 0
        const { claims } = setupServer({
            streamHandlers: {
                'job-cont': () => {
                    attempt += 1
                    const headers: Record<string, string> = {
                        'content-type': 'application/json',
                        'x-model-job-upstream-status': '200',
                    }
                    if (withContentLength) headers['content-length'] = String(fullBytes)
                    const body = attempt === 1 ? sseStream(truncated) : sseStream(OPENAI_JSON_HELLO)
                    return new Response(body, { status: 200, headers })
                },
            },
        })
        const record = makeJob({
            id: 'job-cont',
            generationId: 'gen-2',
            isContinue: true,
            streaming: false,
            decoupledStreaming: false,
            ...(withJobBytes ? { bytes: fullBytes } : {}),
        }) as any

        await expect(recovery.recoverTerminalJob(record)).rejects.toThrow('incomplete')
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: ')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(false)
        expect(char.reloadKeys).toBe(0)
        expect(after).not.toHaveBeenCalled()
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])

        await recovery.recoverTerminalJob(record)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(true)
        expect(char.reloadKeys).toBe(1)
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(1)
        expect(claims()).toEqual(['/api/model-jobs/job-cont/claim'])
    })

    test('short body during recoverModelJobs schedules bounded retry and recovers on replay', async () => {
        vi.useFakeTimers()
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [makeContinuationMessage('Hi: ')] })
        mocks.db.characters = [makeChar(chat)]
        const fullBytes = byteLen(OPENAI_SSE)
        let attempt = 0
        const { claims } = setupServer({
            unclaimed: [makeJob({
                id: 'job-cont',
                generationId: 'gen-2',
                isContinue: true,
                streaming: true,
                decoupledStreaming: false,
                bytes: fullBytes,
            })],
            active: [],
            streamHandlers: {
                'job-cont': () => {
                    attempt += 1
                    const body = attempt === 1 ? sseStream(OPENAI_SSE_FIRST_EVENT) : sseStream(OPENAI_SSE)
                    return new Response(body, {
                        status: 200,
                        headers: { 'content-type': 'text/event-stream', 'x-model-job-upstream-status': '200' },
                    })
                },
            },
        })

        await recovery.recoverModelJobs()
        expect(chat.message[0].data).toBe('Hi: ')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(false)
        expect(claims()).toEqual([])

        await vi.advanceTimersByTimeAsync(3000)
        expect(chat.message[0].data).toBe('Hi: Hello')
        expect(chat.message[0].generationInfo.continuation.applied).toBe(true)
        expect(claims()).toEqual(['/api/model-jobs/job-cont/claim'])
    })
})
