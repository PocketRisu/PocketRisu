import { beforeEach, describe, expect, test, vi } from 'vitest'
import { LLMFormat } from 'src/ts/model/modellist'

const mocks = vi.hoisted(() => ({
    db: {
        google: { projectId: 'proj', accessToken: 'g-key' },
        vertexRegion: 'us-central1',
        vertexAccessToken: '',
        vertexAccessTokenExpires: 0,
        gptVisionQuality: 'medium',
        streamGeminiThoughts: false,
        simplifiedToolUse: false,
        requestRetrys: 0,
        jsonSchemaEnabled: false,
        customParameters: [],
        antiServerOverloads: false,
    } as any,
    fetchNative: vi.fn(),
    saveInlayedSignature: vi.fn(async () => {}),
    notifyError: vi.fn(),
}))

vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db,
    setDatabase: vi.fn(),
    getCurrentChat: () => null,
    getCurrentCharacter: () => null,
}))
vi.mock('src/ts/globalApi.svelte', () => ({
    fetchNative: mocks.fetchNative,
    textifyReadableStream: async (body: ReadableStream<Uint8Array> | null) => {
        if (!body) return ''
        return new Response(body).text()
    },
}))
vi.mock('src/ts/process/files/inlays', () => ({
    saveInlayedSignature: mocks.saveInlayedSignature,
    setInlayAsset: vi.fn(),
    writeInlayImage: vi.fn(),
}))
vi.mock('src/ts/process/templates/jsonSchema', () => ({
    extractJSON: (t: string) => t,
    getGeneralJSONSchema: (s: unknown) => s,
}))
vi.mock('src/ts/process/mcp/mcp', () => ({
    callTool: vi.fn(async () => []),
    decodeToolCall: vi.fn(async () => null),
    encodeToolCall: vi.fn(async () => ''),
}))
vi.mock('src/ts/alert', () => ({
    notifyError: mocks.notifyError,
}))
vi.mock('src/ts/stores.svelte', () => ({
    bodyIntercepterStore: [],
    selIdState: { selId: -1 },
    DBState: { db: mocks.db },
}))

import { requestGoogleCloudVertex } from './google'

function streamFromByteChunks(chunks: Uint8Array[]): ReadableStream<Uint8Array> {
    return new ReadableStream<Uint8Array>({
        start(controller) {
            for (const c of chunks) {
                controller.enqueue(c)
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
        aiModel: 'gemini-test',
        maxTokens: 1024,
        useStreaming: true,
        bias: {},
        formated: [{ role: 'user', content: 'hi' }],
        modelInfo: {
            id: 'gemini-test',
            internalID: 'gemini-test',
            format: LLMFormat.GoogleCloud,
            flags: [],
            parameters: [],
        },
        ...overrides,
    }
}

describe('google requestGoogleCloudVertex fixes', () => {
    beforeEach(() => {
        mocks.fetchNative.mockReset()
        mocks.saveInlayedSignature.mockClear()
        mocks.notifyError.mockClear()
    })

    test('streaming preserves split multi-byte UTF-8 characters and final data before [DONE]', async () => {
        const full =
            'data: {"candidates":[{"content":{"parts":[{"text":"안녕"}]}}]}\n\n' +
            'data: [DONE]\n\n'
        const encoded = new TextEncoder().encode(full)
        // Find first byte of '안' (0xEC 0x95 0x88) and split right through the middle of the UTF-8 sequence.
        const splitIdx = encoded.indexOf(0xec) + 1
        expect(splitIdx).toBeGreaterThan(1)
        const sse = streamFromByteChunks([
            encoded.slice(0, splitIdx),
            encoded.slice(splitIdx),
        ])
        mocks.fetchNative.mockResolvedValueOnce(new Response(sse, { status: 200 }))

        const res = await requestGoogleCloudVertex(makeArg())
        expect(res.type).toBe('streaming')
        const finalText = await readLastChunkText(res.result as ReadableStream<{ [key: string]: string }>)
        expect(finalText).toBe('안녕')
    })

    test('streaming with saveSignatures saves signature once per part across multiple chunks', async () => {
        const enc = new TextEncoder()
        const chunk1 = enc.encode('data: {"candidates":[{"content":{"parts":[{"text":"Part1","thoughtSignature":"sig-1"}]}}]}\n\n')
        const chunk2 = enc.encode('data: {"candidates":[{"content":{"parts":[{"text":"Part2"}]}}]}\n\n')
        const sse = streamFromByteChunks([chunk1, chunk2])
        mocks.fetchNative.mockResolvedValueOnce(new Response(sse, { status: 200 }))

        const res = await requestGoogleCloudVertex(makeArg({ saveSignatures: true }))
        expect(res.type).toBe('streaming')
        await readLastChunkText(res.result as ReadableStream<{ [key: string]: string }>)
        expect(mocks.saveInlayedSignature).toHaveBeenCalledTimes(1)
    })

    test('non-streaming handles thoughtSignature without part.text when saveSignatures is enabled', async () => {
        mocks.fetchNative
            .mockResolvedValueOnce(new Response(JSON.stringify({
                candidates: [{
                    content: {
                        parts: [{
                            thoughtSignature: 'sig-only',
                            functionCall: { name: 'noop', args: {} },
                        }],
                    },
                }],
            }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
            .mockResolvedValueOnce(new Response(JSON.stringify({
                candidates: [{
                    content: {
                        parts: [{ text: 'done' }],
                    },
                }],
            }), { status: 200, headers: { 'Content-Type': 'application/json' } }))

        const res = await requestGoogleCloudVertex(makeArg({
            useStreaming: false,
            saveSignatures: true,
        }))
        expect(res.type).toBe('success')
        expect(res.result).toContain('done')
    })
})
