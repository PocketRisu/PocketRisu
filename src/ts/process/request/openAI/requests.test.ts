import { beforeEach, describe, expect, test, vi } from 'vitest'
import { LLMFlags, LLMFormat } from 'src/ts/model/modellist'

const mocks = vi.hoisted(() => ({
    db: {
        openAIKey: 'oai-key',
        requestRetrys: 0,
        simplifiedToolUse: false,
        customParameters: [],
        localNetworkMode: false,
        newOAIHandle: false,
        generationSeed: 0,
        jsonSchemaEnabled: false,
        OAIPrediction: '',
        useInstructPrompt: false,
        reverseProxyOobaMode: false,
        proxyRequestModel: '',
        customProxyRequestModel: '',
    } as any,
    fetchNative: vi.fn(),
    callTool: vi.fn(async () => [{ type: 'text', text: 'tool-output' }]),
    encodeToolCall: vi.fn(async () => '<tool_call>encoded</tool_call>'),
}))

vi.mock('src/lang', () => ({
    language: new Proxy({}, { get: (_t, key) => String(key) }),
}))
vi.mock('src/ts/alert', () => ({
    notifyError: vi.fn(),
}))
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db,
    getCurrentChat: () => null,
    getCurrentCharacter: () => null,
}))
vi.mock('src/ts/globalApi.svelte', () => ({
    fetchNative: mocks.fetchNative,
    globalFetch: vi.fn(),
    textifyReadableStream: async (body: ReadableStream<Uint8Array> | null) => {
        if (!body) return ''
        return new Response(body).text()
    },
}))
vi.mock('src/ts/tokenizer', () => ({
    strongBan: vi.fn(async (_w: string, b: Record<number, number>) => b),
    tokenizeNum: vi.fn(async () => []),
}))
vi.mock('src/ts/model/openrouter', () => ({
    getFreeOpenRouterModels: vi.fn(async () => 'openrouter/free'),
}))
vi.mock('src/ts/process/mcp/mcp', () => ({
    callTool: mocks.callTool,
    decodeToolCall: vi.fn(async () => null),
    encodeToolCall: mocks.encodeToolCall,
}))
vi.mock('src/ts/process/files/inlays', () => ({
    supportsInlayImage: () => false,
}))
vi.mock('src/ts/process/templates/jsonSchema', () => ({
    extractJSON: (t: string) => t,
    getOpenAIJSONSchema: (s: unknown) => s,
}))
vi.mock('src/ts/process/templates/chatTemplate', () => ({
    applyChatTemplate: () => '',
}))

import { requestOpenAI } from './requests'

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
        aiModel: 'gpt-4o',
        maxTokens: 1024,
        useStreaming: true,
        bias: {},
        biasString: [],
        formated: [{ role: 'user', content: 'hi' }],
        modelInfo: {
            id: 'gpt-4o',
            internalID: 'gpt-4o',
            format: LLMFormat.OpenAICompatible,
            flags: [],
            parameters: [],
        },
        ...overrides,
    }
}

describe('openAI requestOpenAI getTranStream fixes', () => {
    beforeEach(() => {
        mocks.fetchNative.mockReset()
        mocks.callTool.mockClear()
    })

    test('reasoning-only chunk does not emit literal undefined and preserves tool_calls', async () => {
        const toolStream = sseStreamFromChunks([
            'data: {"choices":[{"index":0,"delta":{"reasoning_content":"Thinking...","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"ping","arguments":"{}"}}]}}]}\n\n' +
            'data: [DONE]\r\n\r\n',
        ])
        const followupStream = sseStreamFromChunks([
            'data: {"choices":[{"index":0,"delta":{"content":"Pong"}}]}\n\n' +
            'data: [DONE]\r\n\r\n',
        ])
        mocks.fetchNative
            .mockResolvedValueOnce(new Response(toolStream, {
                status: 200,
                headers: { 'Content-Type': 'text/event-stream' },
            }))
            .mockResolvedValueOnce(new Response(followupStream, {
                status: 200,
                headers: { 'Content-Type': 'text/event-stream' },
            }))

        const res = await requestOpenAI(makeArg({
            tools: [{ name: 'ping', description: 'ping', inputSchema: { type: 'object', properties: {} } }],
        }))
        expect(res.type).toBe('streaming')
        const finalText = await readLastChunkText(res.result as ReadableStream<{ [key: string]: string }>)
        expect(mocks.callTool).toHaveBeenCalledTimes(1)
        expect(finalText).not.toContain('undefined')
        expect(finalText).toContain('<Thoughts>\nThinking...\n</Thoughts>')
        expect(finalText).toContain('Pong')
    })

    test('deepSeekThinkingOutput handles reasoning-only chunk when readed["0"] is undefined', async () => {
        const sse = sseStreamFromChunks([
            'data: {"choices":[{"index":0,"delta":{"reasoning_content":"Step 1"}}]}\r\n\r\n' +
            'data: [DONE]\r\n\r\n',
        ])
        mocks.fetchNative.mockResolvedValueOnce(new Response(sse, {
            status: 200,
            headers: { 'Content-Type': 'text/event-stream' },
        }))

        const res = await requestOpenAI(makeArg({
            modelInfo: {
                id: 'deepseek-r1',
                internalID: 'deepseek-r1',
                format: LLMFormat.OpenAICompatible,
                flags: [LLMFlags.deepSeekThinkingOutput],
                parameters: [],
            },
        }))
        expect(res.type).toBe('streaming')
        const finalText = await readLastChunkText(res.result as ReadableStream<{ [key: string]: string }>)
        expect(finalText).toBe('<Thoughts>\nStep 1\n</Thoughts>\n')
    })

    test('deepSeekThinkingOutput extracts think tags and handles large unclosed content linearly without ReDoS', async () => {
        const normalSse = sseStreamFromChunks([
            'data: {"choices":[{"index":0,"delta":{"content":"<think>chain of thought</think>Final answer"}}]}\n\n' +
            'data: [DONE]\n\n',
        ])
        mocks.fetchNative.mockResolvedValueOnce(new Response(normalSse, {
            status: 200,
            headers: { 'Content-Type': 'text/event-stream' },
        }))

        const normalRes = await requestOpenAI(makeArg({
            modelInfo: {
                id: 'deepseek-r1',
                internalID: 'deepseek-r1',
                format: LLMFormat.OpenAICompatible,
                flags: [LLMFlags.deepSeekThinkingOutput],
                parameters: [],
            },
        }))
        expect(normalRes.type).toBe('streaming')
        expect(await readLastChunkText(normalRes.result as ReadableStream<{ [key: string]: string }>)).toBe(
            '<Thoughts>\nchain of thought\n</Thoughts>\nFinal answer'
        )

        const largeUnclosed = 'x'.repeat(60_000)
        const adversarialSse = sseStreamFromChunks([
            `data: ${JSON.stringify({ choices: [{ index: 0, delta: { content: largeUnclosed } }] })}\n\n` +
            'data: [DONE]\n\n',
        ])
        mocks.fetchNative.mockResolvedValueOnce(new Response(adversarialSse, {
            status: 200,
            headers: { 'Content-Type': 'text/event-stream' },
        }))

        const t0 = performance.now()
        const advRes = await requestOpenAI(makeArg({
            modelInfo: {
                id: 'deepseek-r1',
                internalID: 'deepseek-r1',
                format: LLMFormat.OpenAICompatible,
                flags: [LLMFlags.deepSeekThinkingOutput],
                parameters: [],
            },
        }))
        expect(advRes.type).toBe('streaming')
        const advText = await readLastChunkText(advRes.result as ReadableStream<{ [key: string]: string }>)
        const elapsed = performance.now() - t0
        expect(advText).toBe(largeUnclosed)
        expect(elapsed).toBeLessThan(500)
    })
})
