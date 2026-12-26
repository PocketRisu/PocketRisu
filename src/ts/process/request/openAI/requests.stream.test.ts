import { callTool } from '../../mcp/mcp'
import { beforeEach, describe, expect, it, vi } from 'vitest'

import { LLMFlags, LLMFormat, LLMProvider, LLMTokenizer } from 'src/ts/model/types'
import { __testOpenAIRequestsAPI } from './requests'

const mocks = vi.hoisted(() => ({
    db: {
        OaiCompAPIKeys: {},
        additionalParams: [],
        autofillRequestUrl: false,
        customModels: [],
        gptVisionQuality: 'high',
        jsonSchema: '{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}',
        jsonSchemaEnabled: false,
        localNetworkMode: false,
        modelTools: [] as string[],
        newOAIHandle: true,
        nanogptKey: 'nanogpt-key',
        nanogptProvider: '',
        nanogptRequestModel: 'nanogpt-model',
        nanogptUseSubscriptionEndpoint: false,
        openAIKey: 'openai-key',
        proxyKey: 'proxy-key',
        requestRetrys: 0,
        reasoningEffort: 2,
        seperateParametersEnabled: false,
        simplifiedToolUse: false,
        strictJsonSchema: true,
        temperature: 70,
        top_p: 0.9,
        verbosity: 0,
    },
    fetchNative: vi.fn(),
    globalFetch: vi.fn(),
}))

vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db,
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    fetchNative: mocks.fetchNative,
    globalFetch: mocks.globalFetch,
    textifyReadableStream: vi.fn(),
}))

vi.mock('src/lang', () => ({
    language: { errors: { httpError: 'HTTP ' } },
}))

vi.mock('src/ts/alert', () => ({
    alertError: vi.fn(),
}))

vi.mock('src/ts/network/localNetwork', () => ({
    isLocalNetworkUrl: () => false,
}))

vi.mock('../../templates/jsonSchema', () => ({
    extractJSON: (data: string) => data,
    getOpenAIJSONSchema: () => ({
        name: 'format',
        strict: true,
        schema: { type: 'object', properties: { answer: { type: 'string' } }, required: ['answer'], additionalProperties: false },
    }),
}))

vi.mock('src/ts/process/templates/jsonSchema', () => ({
    extractJSON: (data: string) => data,
    getOpenAIJSONSchema: () => ({
        name: 'format',
        strict: true,
        schema: { type: 'object', properties: { answer: { type: 'string' } }, required: ['answer'], additionalProperties: false },
    }),
}))

vi.mock('../../templates/chatTemplate', () => ({
    applyChatTemplate: vi.fn(),
}))

vi.mock('src/ts/process/templates/chatTemplate', () => ({
    applyChatTemplate: vi.fn(),
}))

vi.mock('src/ts/model/modellist', () => ({
    LLMFlags: {
        DeveloperRole: 14,
        OAICompletionTokens: 13,
        deepSeekPrefix: 17,
        deepSeekThinkingInput: 18,
        deepSeekThinkingOutput: 19,
        deepSeekThinkingToggle: 24,
        kimiK3PreservedThinking: 28,
    },
    LLMFormat: {
        Mistral: 4,
        OpenAIResponseAPI: 18,
    },
    getFreeOpenRouterModels: vi.fn(),
}))

vi.mock('src/ts/tokenizer', () => ({
    strongBan: vi.fn(),
    tokenizeNum: vi.fn(),
}))

vi.mock('src/ts/model/openrouter', () => ({
    getFreeOpenRouterModels: vi.fn(),
}))

vi.mock('src/ts/util', () => ({
    simplifySchema: (schema: unknown) => schema,
}))

vi.mock('../../files/inlays', () => ({
    supportsInlayImage: () => false,
}))

vi.mock('../../mcp/mcp', () => ({
    callTool: vi.fn(),
    decodeToolCall: vi.fn(),
    encodeToolCall: vi.fn(),
}))

const baseArg = (overrides: Record<string, any> = {}) => ({
    aiModel: 'gpt-5-response-api',
    bias: {},
    biasString: [],
    formated: [
        { role: 'system', content: 'Follow policy.' },
        { role: 'user', content: 'Describe this.', multimodals: [{ type: 'image', base64: 'data:image/png;base64,abc' }] },
        { role: 'assistant', content: 'Previous assistant prefill' },
        { role: 'user', content: 'Also read file.', multimodals: [{ type: 'audio', base64: 'data:application/pdf;base64,def' }] },
    ],
    maxTokens: 321,
    mode: 'model',
    modelInfo: {
        flags: [LLMFlags.DeveloperRole],
        format: LLMFormat.OpenAIResponseAPI,
        id: 'gpt-5-response-api',
        internalID: 'gpt-5',
        name: 'GPT-5 Responses',
        parameters: ['temperature', 'top_p', 'reasoning_effort', 'verbosity'],
        provider: LLMProvider.OpenAI,
        tokenizer: LLMTokenizer.Unknown,
    },
    ...overrides,
}) as any

async function collectStream(stream: ReadableStream<Record<string, string>>) {
    const reader = stream.getReader()
    const chunks: Record<string, string>[] = []
    while(true){
        const { done, value } = await reader.read()
        if(done){
            return chunks
        }
        chunks.push(value)
    }
}

describe('OpenAI chat completions stream parser', () => {
    beforeEach(() => {
        mocks.db.jsonSchemaEnabled = false
    })

    it('keeps only unfinished event text buffered and parses each completed SSE event once', async () => {
        const stream = __testOpenAIRequestsAPI.getTranStream(baseArg({
            modelInfo: {
                ...baseArg().modelInfo,
                flags: [],
            },
        }))
        const chunksPromise = collectStream(stream.readable)
        const writer = stream.writable.getWriter()
        const encoder = new TextEncoder()
        const parseSpy = vi.spyOn(JSON, 'parse')

        try{
            await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"Hel"},"index":0}]}\n\n'))
            await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"lo"},"index":0}]}\n\n'))
            await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"!"},"index":0}]}\n\n'))
            await writer.write(encoder.encode('data: [DONE]\n\n'))
            await writer.close()

            const chunks = await chunksPromise
            expect(chunks.at(-1)?.['0']).toBe('Hello!')
            expect(parseSpy).toHaveBeenCalledTimes(3)
        }
        finally{
            parseSpy.mockRestore()
        }
    })

    it('preserves split UTF-8 text across chunk boundaries', async () => {
        const stream = __testOpenAIRequestsAPI.getTranStream(baseArg({
            modelInfo: {
                ...baseArg().modelInfo,
                flags: [],
            },
        }))
        const chunksPromise = collectStream(stream.readable)
        const writer = stream.writable.getWriter()
        const encoder = new TextEncoder()
        const bytes = encoder.encode('data: {"choices":[{"delta":{"content":"Hi 😀"},"index":0}]}\n\n')
        const emojiStart = bytes.findIndex((byte, index) => byte === 0xf0 && bytes[index + 1] === 0x9f)

        await writer.write(bytes.slice(0, emojiStart + 2))
        await writer.write(bytes.slice(emojiStart + 2))
        await writer.close()

        const chunks = await chunksPromise
        expect(chunks.at(-1)?.['0']).toBe('Hi 😀')
    })

    it('joins multiple data lines in one SSE event', async () => {
        const stream = __testOpenAIRequestsAPI.getTranStream(baseArg({
            modelInfo: {
                ...baseArg().modelInfo,
                flags: [],
            },
        }))
        const chunksPromise = collectStream(stream.readable)
        const writer = stream.writable.getWriter()
        const encoder = new TextEncoder()

        await writer.write(encoder.encode('data: {"choices":\ndata: [{"delta":{"content":"Hi"},"index":0}]}\n\n'))
        await writer.close()

        const chunks = await chunksPromise
        expect(chunks.at(-1)?.['0']).toBe('Hi')
    })

    it('waits for split JSON lines and accumulates tool call deltas', async () => {
        const stream = __testOpenAIRequestsAPI.getTranStream(baseArg({
            modelInfo: {
                ...baseArg().modelInfo,
                flags: [],
            },
        }))
        const chunksPromise = collectStream(stream.readable)
        const writer = stream.writable.getWriter()
        const encoder = new TextEncoder()

        await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"Hi","tool_calls":[{"index":0,"id":"call_1","function":{"name":"lookup","arguments":"{\\"q\\":"}}]},"index":0}]'))
        await writer.write(encoder.encode('}\n\n'))
        await writer.write(encoder.encode('data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\\"x\\"}"}}]},"index":0}]}\n\n'))
        await writer.close()

        const chunks = await chunksPromise
        expect(chunks.at(-1)?.['0']).toBe('Hi')
        expect(JSON.parse(chunks.at(-1)?.['__tool_calls'] ?? '{}')).toEqual({
            0: {
                id: 'call_1',
                type: 'function',
                function: {
                    name: 'lookup',
                    arguments: '{"q":"x"}',
                },
            },
        })
    })

    it('accumulates structured reasoning and content across events', async () => {
        const stream = __testOpenAIRequestsAPI.getTranStream(baseArg({
            modelInfo: {
                ...baseArg().modelInfo,
                flags: [],
            },
        }))
        const chunksPromise = collectStream(stream.readable)
        const writer = stream.writable.getWriter()
        const encoder = new TextEncoder()

        await writer.write(encoder.encode('data: {"choices":[{"delta":{"reasoning_content":"Think "},"index":0}]}\n\n'))
        await writer.write(encoder.encode('data: {"choices":[{"delta":{"reasoning_content":"step"},"index":0}]}\n\n'))
        await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"Answer"},"index":0}]}\n\n'))
        await writer.close()

        const chunks = await chunksPromise
        expect(chunks.at(-1)?.['0']).toBe('<Thoughts>\nThink step\n</Thoughts>\nAnswer')
    })

    it('extracts tagged reasoning after the closing tag arrives', async () => {
        const stream = __testOpenAIRequestsAPI.getTranStream(baseArg({
            modelInfo: {
                ...baseArg().modelInfo,
                flags: [LLMFlags.deepSeekThinkingOutput],
            },
        }))
        const chunksPromise = collectStream(stream.readable)
        const writer = stream.writable.getWriter()
        const encoder = new TextEncoder()

        await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"<think>Plan"},"index":0}]}\n\n'))
        await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":" more"},"index":0}]}\n\n'))
        await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"</think>Answer"},"index":0}]}\n\n'))
        await writer.close()

        const chunks = await chunksPromise
        expect(chunks.at(-1)?.['0']).toBe('<Thoughts>\nPlan more\n</Thoughts>\nAnswer')
    })

    it('keeps multi-generation choices separate across events', async () => {
        const stream = __testOpenAIRequestsAPI.getTranStream(baseArg({
            modelInfo: {
                ...baseArg().modelInfo,
                flags: [],
            },
            multiGen: true,
        }))
        const chunksPromise = collectStream(stream.readable)
        const writer = stream.writable.getWriter()
        const encoder = new TextEncoder()

        await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"A"},"index":0},{"delta":{"content":"B"},"index":1}]}\n\n'))
        await writer.write(encoder.encode('data: {"choices":[{"delta":{"content":"C"},"index":0},{"delta":{"content":"D"},"index":1}]}\n\n'))
        await writer.close()

        const chunks = await chunksPromise
        expect(chunks.at(-1)).toMatchObject({
            '0': 'AC',
            '1': 'BD',
        })
    })
})

it('accepts a final reason without text and no trailing blank line', async () => {
    const stream = __testOpenAIRequestsAPI.getTranStream(baseArg())
    const chunks = collectStream(stream.readable)
    const writer = stream.writable.getWriter()
    await writer.write(new TextEncoder().encode('data:{"choices":[{"delta":{"content":"hello"}}]}\r\n\r\ndata:{"choices":[{"delta":{},"finish_reason":"length"}]}'))
    await writer.close()
    expect((await chunks).at(-1)).toMatchObject({ '0': 'hello', __finish_reason: 'length' })
})

it.each(['empty stream', 'missing body'])('runs a tool once with a follow-up %s', async (kind) => {
    const call = { id: 'one', function: { name: 'lookup', arguments: '{}' } }
    const input = new ReadableStream<Record<string, string>>({
        start(controller) {
            controller.enqueue({ '0': 'reply', __tool_calls: JSON.stringify([call]) })
            controller.close()
        },
    })
    vi.mocked(callTool).mockReset().mockResolvedValue([{ type: 'text', text: 'ok' }])
    mocks.fetchNative.mockReset()
        .mockResolvedValueOnce(new Response(kind === 'missing body' ? null : new ReadableStream({ start(c) { c.close() } }),
            { headers: { 'content-type': 'text/event-stream' } }))
        .mockRejectedValue(new Error('duplicate tool request'))
    const next = __testOpenAIRequestsAPI.wrapToolStream(input, { messages: [] }, {}, 'https://test.example', baseArg({ tools: [{ name: 'lookup' }] }))
    await collectStream(next)
    expect(callTool).toHaveBeenCalledOnce()
    expect(mocks.fetchNative).toHaveBeenCalledOnce()
})

it('cancels an unfinished tool stream without executing a pending call', async () => {
    const cancel = vi.fn()
    vi.mocked(callTool).mockClear()
    const input = new ReadableStream<Record<string, string>>({
        start(controller) {
            controller.enqueue({ '0': '', __tool_calls: JSON.stringify([{ id: 'one', function: { name: 'lookup', arguments: '{}' } }]) })
        },
        cancel,
    })
    const next = __testOpenAIRequestsAPI.wrapToolStream(input, { messages: [] }, {}, 'https://test.example', baseArg({ tools: [{ name: 'lookup' }] }))
    const reader = next.getReader()
    await reader.read()
    await reader.cancel('stop')
    expect(cancel).toHaveBeenCalledWith('stop')
    expect(callTool).not.toHaveBeenCalled()
})
