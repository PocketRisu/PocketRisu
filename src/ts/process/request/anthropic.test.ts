import { beforeEach, describe, expect, test, vi } from 'vitest'
import { LLMFormat } from 'src/ts/model/modellist'

const mocks = vi.hoisted(() => ({
    db: {
        claudeAPIKey: 'test-key',
        proxyKey: 'proxy-key',
        autofillRequestUrl: false,
        claudeRetrivalCaching: false,
        claudeBatching: false,
        claude1HourCaching: false,
        usePlainFetch: false,
        thinkingType: 'off',
        antiServerOverloads: true,
        customParameters: [],
    } as any,
    fetchNative: vi.fn(),
    globalFetch: vi.fn(),
}))

vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db,
    getCurrentChat: () => null,
    getCurrentCharacter: () => null,
}))
vi.mock('src/ts/globalApi.svelte', () => ({
    fetchNative: mocks.fetchNative,
    globalFetch: mocks.globalFetch,
    textifyReadableStream: async (body: ReadableStream<Uint8Array> | null) => {
        if (!body) return ''
        return new Response(body).text()
    },
}))
vi.mock('src/ts/observer.svelte', () => ({
    registerClaudeObserver: vi.fn(),
}))
vi.mock('src/ts/process/mcp/mcp', () => ({
    callTool: vi.fn(async () => []),
    decodeToolCall: vi.fn(async () => null),
    encodeToolCall: vi.fn(async () => ''),
}))
vi.mock('src/ts/process/templates/jsonSchema', () => ({
    extractJSON: (t: string) => t,
}))

import { requestClaude } from './anthropic'

function sseStreamFromChunks(chunks: string[]): ReadableStream<Uint8Array> {
    const enc = new TextEncoder()
    return new ReadableStream<Uint8Array>({
        start(controller) {
            for (const c of chunks) {
                controller.enqueue(enc.encode(c))
            }
            controller.close()
        },
    })
}

async function readLastChunkText(stream: ReadableStream<{ [key: string]: string }>): Promise<string> {
    const reader = stream.getReader()
    let last = ''
    while (true) {
        const { done, value } = await reader.read()
        if (done) break
        if (value && typeof value['0'] === 'string') {
            last = value['0']
        }
    }
    return last
}

function makeArg(overrides: Record<string, any> = {}): any {
    return {
        aiModel: 'claude-test',
        maxTokens: 1024,
        useStreaming: true,
        bias: {},
        formated: [{ role: 'user', content: 'hi' }],
        modelInfo: {
            id: 'claude-test',
            internalID: 'claude-test',
            format: LLMFormat.Anthropic,
            flags: [],
            parameters: [],
        },
        ...overrides,
    }
}

describe('anthropic requestClaude fixes', () => {
    beforeEach(() => {
        mocks.fetchNative.mockReset()
        mocks.globalFetch.mockReset()
        mocks.db.antiServerOverloads = true
    })

    test('streaming preserves the final SSE delta before EOF', async () => {
        const sse = sseStreamFromChunks([
            'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}\n\n',
            'data: {"type":"content_block_delta","delta":{"type":"text_delta","text":" world"}}\n',
        ])
        mocks.fetchNative.mockResolvedValueOnce(new Response(sse, { status: 200 }))

        const res = await requestClaude(makeArg())
        expect(res.type).toBe('streaming')
        const finalText = await readLastChunkText(res.result as ReadableStream<{ [key: string]: string }>)
        expect(finalText).toBe('Hello world')
    })

    test('streaming retries on overload without hitting Temporal Dead Zone ReferenceError', async () => {
        const overloadedStream = sseStreamFromChunks([
            'data: {"type":"error","error":{"message":"Overloaded"}}\n\n',
        ])
        const retryStream = sseStreamFromChunks([
            'data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"Recovered"}}\n\n',
        ])
        mocks.fetchNative
            .mockResolvedValueOnce(new Response(overloadedStream, { status: 200 }))
            .mockResolvedValueOnce(new Response(retryStream, { status: 200 }))

        const res = await requestClaude(makeArg())
        expect(res.type).toBe('streaming')
        const finalText = await readLastChunkText(res.result as ReadableStream<{ [key: string]: string }>)
        expect(mocks.fetchNative).toHaveBeenCalledTimes(2)
        expect(finalText).toBe('Recovered')
    })

    test('reverse_proxy keeps multimodal messages instead of mapping them to undefined', async () => {
        const res = await requestClaude(makeArg({
            aiModel: 'reverse_proxy',
            previewBody: true,
            useStreaming: false,
            formated: [{
                role: 'user',
                content: 'Look at image',
                multimodals: [{ type: 'image', base64: 'data:image/png;base64,AAAA' }],
            }],
        }))
        expect(res.type).toBe('success')
        const preview = JSON.parse(res.result as string)
        expect(preview.body.messages).toHaveLength(1)
        expect(preview.body.messages[0]).toBeTruthy()
        expect(preview.body.messages[0].role).toBe('user')
    })
})
