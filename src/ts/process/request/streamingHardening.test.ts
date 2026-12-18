import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

const state = {
    db: {
        antiServerOverloads: true,
        requestRetrys: 0,
        simplifiedToolUse: false,
        streamGeminiThoughts: false,
        jsonSchemaEnabled: false,
        localNetworkMode: false,
    },
}

const fetchNative = vi.fn()
const globalFetch = vi.fn()
const textifyReadableStream = vi.fn(async (stream: ReadableStream<Uint8Array> | null) => {
    if (!stream) return ''
    return await new Response(stream).text()
})
const callTool = vi.fn(async () => [{ type: 'text', text: 'tool result' }])
const notifyError = vi.fn()

vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => state.db,
    setDatabase: vi.fn(),
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    fetchNative,
    globalFetch,
    textifyReadableStream,
}))

vi.mock('src/ts/alert', () => ({
    notifyError,
}))

vi.mock('src/ts/observer.svelte', () => ({
    registerClaudeObserver: vi.fn(),
}))

vi.mock('src/ts/stores.svelte', () => ({
    bodyIntercepterStore: [],
    selIdState: { selId: -1 },
    DBState: { db: state.db },
}))

vi.mock('src/ts/tokenizer', () => ({
    strongBan: vi.fn(),
    tokenizeNum: vi.fn(),
}))

vi.mock('src/ts/model/openrouter', () => ({
    getFreeOpenRouterModels: vi.fn(),
}))

vi.mock('src/ts/network/localNetwork', () => ({
    isLocalNetworkUrl: () => false,
}))

vi.mock('src/ts/process/mcp/mcp', () => ({
    callTool,
    decodeToolCall: vi.fn(),
    encodeToolCall: vi.fn(async () => ''),
}))

vi.mock('src/ts/process/files/inlays', () => ({
    supportsInlayImage: vi.fn(),
    saveInlayedSignature: vi.fn(),
    setInlayAsset: vi.fn(),
    writeInlayImage: vi.fn(),
}))

const { requestClaudeHTTP } = await import('./anthropic')
const { wrapToolStream: wrapOpenAIToolStream } = await import('./openAI/requests')
const { geminiRetryBackoff, wrapToolStream: wrapGeminiToolStream } = await import('./google')

function sseStream(chunks: string[]): ReadableStream<Uint8Array> {
    const enc = new TextEncoder()
    return new ReadableStream({
        start(controller) {
            for (const c of chunks) controller.enqueue(enc.encode(c))
            controller.close()
        },
    })
}

describe('Streaming & tool-stream hardening', () => {
    beforeEach(() => {
        state.db = {
            antiServerOverloads: true,
            requestRetrys: 0,
            simplifiedToolUse: false,
            streamGeminiThoughts: false,
            jsonSchemaEnabled: false,
            localNetworkMode: false,
        }
        vi.clearAllMocks()
        fetchNative.mockReset()
        globalFetch.mockReset()
        notifyError.mockReset()
    })

    afterEach(() => {
        vi.useRealTimers()
    })

    test('requestClaudeHTTP buffers only incomplete line, resets on overload retry, and propagates read errors', async () => {
        const enc = new TextEncoder()
        let firstCancelled = false
        const firstStream = new ReadableStream<Uint8Array>({
            start(controller) {
                controller.enqueue(enc.encode('data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"partial "}}\n'))
                controller.enqueue(enc.encode('data: {"type":"error","error":{"message":"Overloaded"}}\n'))
            },
            cancel() {
                firstCancelled = true
            },
        })
        const retryStream = sseStream([
            'data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"Hel',
            'lo"}}\n\ndata: {"type":"content_block_delta","delta":{"type":"text_delta","text":" world"}}\n',
        ])

        fetchNative
            .mockResolvedValueOnce({ status: 200, body: firstStream, headers: new Headers() })
            .mockResolvedValueOnce({ status: 200, body: retryStream, headers: new Headers() })

        const res = await requestClaudeHTTP('https://api.anthropic.com/v1/messages', {}, {}, {
            useStreaming: true,
            formated: [],
            bias: {},
        } as any)

        expect(res.type).toBe('streaming')
        const out: string[] = []
        const reader = (res.result as ReadableStream<Record<string, string>>).getReader()
        while (true) {
            const { done, value } = await reader.read()
            if (done) break
            out.push(value['0'])
        }
        expect(firstCancelled).toBe(true)
        expect(out[out.length - 1]).toBe('Hello world')

        // Error propagation & cancellation
        const failingStream = new ReadableStream<Uint8Array>({
            pull() {
                return Promise.reject(new Error('network reset'))
            },
        })
        fetchNative.mockResolvedValueOnce({ status: 200, body: failingStream, headers: new Headers() })
        const errRes = await requestClaudeHTTP('https://api.anthropic.com/v1/messages', {}, {}, {
            useStreaming: true,
            formated: [],
            bias: {},
        } as any)
        const errReader = (errRes.result as ReadableStream<Record<string, string>>).getReader()
        await expect(errReader.read()).rejects.toThrow('network reset')
    })

    test('requestClaudeHTTP cancel() cancels underlying reader and unlocks stream', async () => {
        let cancelled = false
        const neverEnding = new ReadableStream<Uint8Array>({
            pull() {
                return new Promise(() => {})
            },
            cancel() {
                cancelled = true
            },
        })
        fetchNative.mockResolvedValueOnce({ status: 200, body: neverEnding, headers: new Headers() })

        const res = await requestClaudeHTTP('https://api.anthropic.com/v1/messages', {}, {}, {
            useStreaming: true,
            formated: [],
            bias: {},
        } as any)
        const stream = res.result as ReadableStream
        await stream.cancel()
        expect(cancelled).toBe(true)
        expect(neverEnding.locked).toBe(false)
    })

    test('OpenAI wrapToolStream handles missing Content-Type header and cancels underlying reader on cancel()', async () => {
        // 1. Missing Content-Type on retry response does not throw TypeError
        const initial = new ReadableStream<Record<string, string>>({
            start(controller) {
                controller.enqueue({
                    '0': 'calling tool',
                    __tool_calls: JSON.stringify({
                        0: { id: 'call_1', function: { name: 'lookup', arguments: '{"q":"a"}' } },
                    }),
                })
                controller.close()
            },
        })
        fetchNative.mockResolvedValueOnce(new Response('bad', { status: 200 })) // no Content-Type header

        const wrapped = wrapOpenAIToolStream(initial, { messages: [] }, {}, 'https://api.openai.com/v1/chat/completions', {
            tools: [{ name: 'lookup' }],
            formated: [],
            bias: {},
        } as any)

        const reader = wrapped.getReader()
        while (!(await reader.read()).done) {}
        expect(notifyError).toHaveBeenCalled()

        // 2. cancel() cancels inner stream
        let innerCancelled = false
        const hanging = new ReadableStream<Record<string, string>>({
            pull() {
                return new Promise(() => {})
            },
            cancel() {
                innerCancelled = true
            },
        })
        const wrapped2 = wrapOpenAIToolStream(hanging, { messages: [] }, {}, 'https://api.openai.com/v1/chat/completions', {
            formated: [],
            bias: {},
        } as any)
        await wrapped2.cancel()
        expect(innerCancelled).toBe(true)
        expect(hanging.locked).toBe(false)
    })

    test('Google wrapToolStream cancels inner stream and geminiRetryBackoff removes abort listener', async () => {
        let innerCancelled = false
        const hanging = new ReadableStream<Record<string, string>>({
            pull() {
                return new Promise(() => {})
            },
            cancel() {
                innerCancelled = true
            },
        })
        const wrapped = wrapGeminiToolStream(hanging, { contents: [] }, {}, 'https://generativelanguage.googleapis.com', {
            formated: [],
            bias: {},
        } as any)
        await wrapped.cancel()
        expect(innerCancelled).toBe(true)
        expect(hanging.locked).toBe(false)

        vi.useFakeTimers()
        const ac = new AbortController()
        const removeSpy = vi.spyOn(ac.signal, 'removeEventListener')
        const backoff = geminiRetryBackoff(1, ac.signal)
        await vi.advanceTimersByTimeAsync(1000)
        await backoff
        expect(removeSpy).toHaveBeenCalledWith('abort', expect.any(Function))
    })
})
