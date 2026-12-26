import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import { requestChatDataMain } from '../request'

const mocks = vi.hoisted(() => ({
    db: { nodeOnlyServerSideRequests: false, requestLogEnabled: true, showRequestStatus: false },
    native: vi.fn(),
    intercept: vi.fn(),
    preset: {
        id: 'sample', name: 'Test', userValues: {},
        profileSnapshot: {
            adapterKind: 'openai-compatible', providerBaseId: 'demo',
            endpoint: { kind: 'static', url: 'https://example.test/chat' },
            auth: { kind: 'bearer', fields: ['apiKey'] },
            schema: [], modelId: 'demo', defaults: { temperature: 1 },
            headerTemplate: { 'Content-Type': 'application/json' },
        },
    },
}))
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db, getCurrentChat: () => ({}), getCurrentCharacter: () => ({}),
}))
vi.mock('src/ts/globalApi.svelte', () => ({
    forageStorage: { createAuth: async () => 'test-auth' }, fetchNative: mocks.native,
}))
vi.mock('src/ts/log', () => ({ getClientId: () => 'test' }))
vi.mock('src/ts/stores.svelte', () => ({ bodyIntercepterStore: [{ id: 'a', callback: mocks.intercept }] }))
vi.mock('../modelPresetBinding', () => ({
    resolveChatModelBinding: () => ({ kind: 'modelPreset', preset: mocks.preset }),
    applyPromptPresetParams: (preset: unknown) => preset,
    buildModelPresetCredential: () => ({ apiKey: 'wire-secret' }),
    presetSupportsVision: () => false,
}))
vi.mock('src/ts/plugins/plugins.svelte', () => ({ pluginV2: { replacerafterRequest: new Set() } }))
vi.mock('src/ts/parser/parser.svelte', () => ({ risuChatParser: vi.fn(), risuEscape: (s: string) => s, risuUnescape: (s: string) => s }))
vi.mock('src/ts/model/modellist', async () => ({ ...await import('src/ts/model/types'), getModelInfo: vi.fn() }))
vi.mock('src/lang', () => ({ language: {} }))
vi.mock('src/ts/util', () => ({ simplifySchema: vi.fn(), sleep: vi.fn() }))
vi.mock('src/ts/process/models/nai', () => ({}))
vi.mock('src/ts/process/prompt', () => ({}))
vi.mock('src/ts/process/stringlize', () => ({}))
vi.mock('src/ts/process/templates/chatTemplate', () => ({}))
vi.mock('src/ts/process/transformers', () => ({}))
vi.mock('src/ts/tokenizer', () => ({}))
vi.mock('src/ts/process/mcp/mcp', () => ({ decodeToolCall: vi.fn() }))
vi.mock('src/ts/process/request/anthropic', () => ({}))
vi.mock('src/ts/process/request/google', () => ({}))
vi.mock('src/ts/process/request/openAI/requests', () => ({}))
vi.mock('src/ts/process/request/shared', () => ({}))
vi.mock('src/ts/process/triggers', () => ({ runTrigger: vi.fn() }))

const answer = JSON.stringify({ choices: [{ message: { content: 'ok' } }] })
const logs: { requestBody: string }[] = []
const posts: { body: string, headers: Record<string, string> }[] = []
let fallback = false
function request(previewBody = false) {
    return requestChatDataMain({
        formated: [{ role: 'user', content: 'hello' }], bias: {}, tools: [],
        realChatId: 'chat', chatId: 'gen', previewBody,
    }, 'model')
}

beforeEach(() => {
    logs.length = posts.length = 0
    mocks.db.nodeOnlyServerSideRequests = fallback = false
    mocks.intercept.mockReset().mockImplementation(async body => ({ ...body, temperature: 0.5 }))
    mocks.native.mockReset().mockImplementation(async () => new Response(answer, { headers: { 'content-type': 'application/json' } }))
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = String(input)
        if (url === '/api/model-jobs') {
            posts.push(JSON.parse(String(init?.body)))
            return fallback ? new Response('', { status: 503 }) : Response.json({ jobId: 'j' })
        }
        if (url === '/api/model-jobs/j/stream') return new Response(answer, {
            headers: { 'content-type': 'application/json', 'x-model-job-upstream-status': '200' },
        })
        if (url === '/api/model-jobs/j') return Response.json({ status: 'done', bytes: answer.length })
        if (url === '/api/model-jobs/j/claim') return Response.json({ ok: true })
        if (url === '/api/request-logs') {
            logs.push(...JSON.parse(String(init?.body)))
            return Response.json({ success: true })
        }
        throw new Error('unexpected route ' + url)
    })
})
afterEach(() => { vi.restoreAllMocks() })

describe('model preset request interceptor', () => {
    test.each(['direct', 'job', 'fallback'])('edits once before request logging and %s transport', async route => {
        mocks.db.nodeOnlyServerSideRequests = route !== 'direct'
        fallback = route === 'fallback'
        const result = await request()
        expect(result).toMatchObject({ type: 'success', result: 'ok' })
        expect(mocks.intercept).toHaveBeenCalledTimes(1)
        expect(mocks.intercept).toHaveBeenCalledWith(expect.objectContaining({ temperature: 1 }), 'preset_openai-compatible')
        expect(JSON.stringify(mocks.intercept.mock.calls)).not.toContain('wire-secret')
        expect(posts).toHaveLength(route === 'direct' ? 0 : 1)
        expect(mocks.native).toHaveBeenCalledTimes(route === 'job' ? 0 : 1)
        await vi.waitFor(() => expect(logs).toHaveLength(1))
        expect(JSON.parse(logs[0].requestBody)).toMatchObject({ model: 'demo', temperature: 0.5 })
        for (const { body, headers } of [...posts, ...mocks.native.mock.calls.map(([, init]) => init)]) {
            expect(body).toBe(logs[0].requestBody)
            expect(headers.Authorization).toBe('Bearer wire-secret')
        }
    })

    test('previews do not submit the prompt to plugins or the transport', async () => {
        mocks.db.nodeOnlyServerSideRequests = true
        expect(await request(true)).toMatchObject({ type: 'success' })
        expect(mocks.intercept).not.toHaveBeenCalled()
        expect(mocks.native).not.toHaveBeenCalled()
        expect(posts).toHaveLength(0)
    })
})
