import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

vi.mock('./storage/database.svelte', () => ({
    getDatabase: () => ({}),
    appVer: '1.19.0',
    nodeOnlyVer: 1,
    defaultSdDataFunc: () => ({}),
    setDatabase: vi.fn(),
    getCurrentCharacter: () => null,
    loadTogglesFromChat: vi.fn(),
}))

vi.mock('./stores.svelte', () => ({
    MobileGUI: { subscribe: (fn: (v: boolean) => void) => { fn(false); return () => {} } },
    botMakerMode: { subscribe: (fn: (v: boolean) => void) => { fn(false); return () => {} } },
    selectedCharID: { subscribe: (fn: (v: number) => void) => { fn(0); return () => {} } },
    loadedStore: { set: vi.fn() },
    DBState: { db: {} },
    LoadingStatusState: { text: '' },
    selIdState: { selId: 0 },
    ReloadGUIPointer: { set: vi.fn() },
    bodyIntercepterStore: [],
    claimLoadingOverlay: vi.fn(),
    chatDeselected: { set: vi.fn() },
}))

vi.mock('./plugins/plugins.svelte', () => ({
    loadPlugins: vi.fn(),
}))

vi.mock('./characterCards', () => ({
    characterURLImport: vi.fn(),
    hubURL: '/hub-proxy',
}))

vi.mock('./characters', () => ({
    updateLorebooks: vi.fn(),
    deselectCharacter: vi.fn(),
}))

vi.mock('./hotkey', () => ({
    initMobileGesture: vi.fn(),
}))

vi.mock('./process/modules', () => ({
    moduleUpdate: vi.fn(),
}))

const { fetchNative, forageStorage } = await import('./globalApi.svelte')

class MockWebSocket {
    static instances: MockWebSocket[] = []
    onmessage: ((ev: MessageEvent) => void) | null = null
    onerror: ((ev: Event) => void) | null = null
    onclose: (() => void) | null = null
    closed = false

    constructor(public readonly url: string) {
        MockWebSocket.instances.push(this)
    }

    emitJson(obj: unknown) {
        this.onmessage?.({ data: JSON.stringify(obj) } as MessageEvent)
    }

    close() {
        this.closed = true
    }
}

describe('fetchNative local_network ProxyJobWS hardening', () => {
    const origFetch = globalThis.fetch
    const origWs = globalThis.WebSocket

    beforeEach(() => {
        MockWebSocket.instances = []
        vi.spyOn(forageStorage, 'createAuth').mockResolvedValue('jwt-token')
        globalThis.WebSocket = MockWebSocket as any
    })

    afterEach(() => {
        globalThis.fetch = origFetch
        globalThis.WebSocket = origWs
        vi.restoreAllMocks()
    })

    test('errors the response stream when a mid-stream WS error frame arrives', async () => {
        globalThis.fetch = vi.fn(async () => new Response(JSON.stringify({ jobId: 'job-1' }), { status: 200 })) as any

        const responsePromise = fetchNative('http://127.0.0.1:8080/v1/chat/completions', {
            method: 'POST',
            body: JSON.stringify({ stream: true }),
            interceptor: 'openai_streaming',
            networkRoute: 'local_network',
        })

        await vi.waitFor(() => expect(MockWebSocket.instances).toHaveLength(1))
        const ws = MockWebSocket.instances[0]
        ws.emitJson({ type: 'upstream_headers', status: 200, headers: { 'content-type': 'text/event-stream' } })

        const res = await responsePromise
        const reader = res.body!.getReader()
        ws.emitJson({ type: 'error', status: 502, message: 'upstream dropped' })

        await expect(reader.read()).rejects.toThrow(/upstream dropped/)
    })

    test('errors the response stream when WebSocket closes abruptly before done event', async () => {
        globalThis.fetch = vi.fn(async () => new Response(JSON.stringify({ jobId: 'job-2' }), { status: 200 })) as any

        const responsePromise = fetchNative('http://127.0.0.1:8080/v1/chat/completions', {
            method: 'POST',
            body: JSON.stringify({ stream: true }),
            interceptor: 'openai_streaming',
            networkRoute: 'local_network',
        })

        await vi.waitFor(() => expect(MockWebSocket.instances).toHaveLength(1))
        const ws = MockWebSocket.instances[0]
        ws.emitJson({ type: 'upstream_headers', status: 200, headers: { 'content-type': 'text/event-stream' } })

        const res = await responsePromise
        const reader = res.body!.getReader()
        ws.onclose?.()

        await expect(reader.read()).rejects.toThrow('WebSocket closed before stream completed')
    })

    test('rethrows abort instead of falling back to /proxy2', async () => {
        const controller = new AbortController()
        const fetchMock = vi.fn<(input: RequestInfo | URL, init?: RequestInit) => Promise<Response>>(
            async () => new Response(JSON.stringify({ jobId: 'job-3' }), { status: 200 })
        )
        globalThis.fetch = fetchMock as any

        const responsePromise = fetchNative('http://127.0.0.1:8080/v1/chat/completions', {
            method: 'POST',
            body: JSON.stringify({ stream: true }),
            interceptor: 'openai_streaming',
            networkRoute: 'local_network',
            signal: controller.signal,
        })

        await vi.waitFor(() => expect(MockWebSocket.instances).toHaveLength(1))
        controller.abort()

        await expect(responsePromise).rejects.toMatchObject({ name: 'AbortError' })
        expect(fetchMock.mock.calls.some(([input]) => String(input) === '/proxy2')).toBe(false)
    })
})
