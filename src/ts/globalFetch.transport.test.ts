import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    db: { usePlainFetch: false, requestLocation: '' },
    recordRequestLog: vi.fn(),
    setRoute: vi.fn(),
    setRequestBody: vi.fn(),
    close: vi.fn(),
}))

vi.mock('./stores.svelte', async () => ({
    DBState: { db: mocks.db },
    selectedCharID: (await import('svelte/store')).writable(-1),
    bodyIntercepterStore: new Set(),
}))
vi.mock('./storage/database.svelte', () => ({ getDatabase: () => mocks.db, getCurrentCharacter: () => null }))
vi.mock('./storage/autoStorage', () => ({ AutoStorage: class { createAuth = async () => 'synthetic-token' } }))
vi.mock('./requestLog', () => ({
    recordRequestLog: mocks.recordRequestLog,
    createRequestLogScope: () => ({
        wrap: (fn: typeof fetch) => fn,
        setRoute: mocks.setRoute,
        setRequestBody: mocks.setRequestBody,
        close: mocks.close,
    }),
    extractLegacyUsage: () => ({}),
}))
vi.mock('./alert', () => ({ alertError: vi.fn(), notifyError: vi.fn(), notifyInfo: vi.fn() }))
for (const id of [
    'streamsaver', './plugins/plugins.svelte', './parser/parser.svelte', './characterCards',
    './update', './gui/animation', './gui/colorscheme', './gui/guisize', './observer.svelte',
    './characters', './hotkey', './process/modules', './log',
]) vi.doMock(id, () => ({}))
vi.mock('./util', () => ({ sleep: async () => {} }))
vi.mock('./platform', () => ({ supportsPatchSync: true }))

const { globalFetch, fetchNative } = await import('./globalApi.svelte')

const target = 'https://api.example.test/v1'
let fetchMock: ReturnType<typeof vi.fn>
let userScriptMock: ReturnType<typeof vi.fn>

beforeEach(() => {
    mocks.db.usePlainFetch = false
    mocks.recordRequestLog.mockClear()
    mocks.setRoute.mockClear()
    mocks.setRequestBody.mockClear()
    mocks.close.mockClear()
    fetchMock = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => new Response('{"ok":true}', {
        status: 200, headers: { 'content-type': 'application/json' },
    }))
    userScriptMock = vi.fn(async () => new Response('{"ok":true}', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    vi.stubGlobal('userScriptFetch', userScriptMock)
})
afterEach(() => vi.unstubAllGlobals())

describe('plugin transport routing', () => {
    it('routes a plugin globalFetch through the server without headers and keeps logging and signal', async () => {
        const controller = new AbortController()
        const result = await globalFetch(target, { omitCredentials: true, method: 'POST', body: { test: true }, abortSignal: controller.signal, logCategory: 'other', logSource: 'plugin' })
        expect(result.ok).toBe(true)
        expect(userScriptMock).not.toHaveBeenCalled()
        expect(fetchMock).toHaveBeenCalledOnce()
        const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit]
        expect(url).toBe('/proxy2')
        expect((init.headers as Record<string, string>)['risu-url']).toBe(encodeURIComponent(target))
        expect((init.headers as Record<string, string>)['risu-redirect']).toBe('manual')
        expect(init.signal).toBe(controller.signal)
        expect(init.redirect).toBe('manual')
        expect(mocks.recordRequestLog).toHaveBeenCalledOnce()
    })

    it('keeps a selected direct plugin globalFetch in the browser with manual redirect and no credentials', async () => {
        mocks.db.usePlainFetch = true
        expect((await globalFetch(target, { omitCredentials: true, method: 'GET' })).ok).toBe(true)
        expect(userScriptMock).not.toHaveBeenCalled()
        const [url, init] = fetchMock.mock.calls[0] as [URL, RequestInit]
        expect(String(url)).toBe(target)
        expect(init).toMatchObject({ credentials: 'omit', redirect: 'manual' })
    })

    it('retains the ordinary userscript route for non-plugin globalFetch', async () => {
        expect((await globalFetch(target, { method: 'GET' })).ok).toBe(true)
        expect(userScriptMock).toHaveBeenCalledOnce()
        expect(fetchMock).not.toHaveBeenCalled()
    })

    it('uses the server route for plugin nativeFetch when server routing is selected', async () => {
        const controller = new AbortController()
        const routes: string[] = []
        const response = await fetchNative(target, { method: 'POST', body: 'test', signal: controller.signal, omitCredentials: true, logCategory: 'other', logSource: 'plugin', onLogRoute: route => routes.push(route) })
        expect(response.ok).toBe(true)
        expect(userScriptMock).not.toHaveBeenCalled()
        const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit]
        expect(url).toBe('/proxy2')
        expect((init.headers as Record<string, string>)['risu-redirect']).toBe('manual')
        expect(init.signal).toBe(controller.signal)
        expect(init.redirect).toBe('manual')
        expect(routes).toEqual(['proxy'])
        expect(mocks.setRoute).toHaveBeenCalledWith('proxy')
        expect(mocks.close).toHaveBeenCalledOnce()
    })

    it('keeps selected direct plugin nativeFetch in the browser and ordinary nativeFetch on userscript', async () => {
        mocks.db.usePlainFetch = true
        const routes: string[] = []
        await fetchNative(target, { method: 'GET', omitCredentials: true, onLogRoute: route => routes.push(route) })
        expect(userScriptMock).not.toHaveBeenCalled()
        const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit]
        expect(url).toBe(target)
        expect(init).toMatchObject({ credentials: 'omit', redirect: 'manual' })
        expect(routes).toEqual(['direct'])
        await fetchNative(target, { method: 'GET' })
        expect(userScriptMock).toHaveBeenCalledOnce()
    })

    it('keeps ordinary nativeFetch direct-first when server mode is selected', async () => {
        const routes: string[] = []
        await fetchNative(target, { method: 'GET', onLogRoute: route => routes.push(route) })
        expect(userScriptMock).not.toHaveBeenCalled()
        expect(fetchMock.mock.calls[0][0]).toBe(target)
        expect(routes).toEqual(['direct'])
    })

    it('retains the selected local network server route for plugin requests', async () => {
        const controller = new AbortController()
        const localUrl = 'http://model.local:4000/v1'
        const result = await globalFetch(localUrl, { method: 'POST', body: { test: true }, omitCredentials: true, networkRoute: 'local_network', abortSignal: controller.signal })
        expect(result.ok).toBe(true)
        expect(userScriptMock).not.toHaveBeenCalled()
        const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit]
        expect(url).toBe('/proxy2')
        expect((init.headers as Record<string, string>)['risu-url']).toBe(encodeURIComponent(localUrl))
        expect(init.signal).toBe(controller.signal)
    })

    it('keeps ordinary proxy requests free of the plugin redirect control', async () => {
        await globalFetch(target, { method: 'GET', headers: {}, plainFetchDeforce: true })
        const globalInit = fetchMock.mock.calls[0][1] as RequestInit
        expect(globalInit.redirect).toBeUndefined()
        expect(globalInit.headers).not.toHaveProperty('risu-redirect')
        fetchMock.mockRejectedValueOnce(new TypeError('network unavailable'))
        await fetchNative(target, { method: 'GET' })
        const nativeInit = fetchMock.mock.calls[2][1] as RequestInit
        expect(fetchMock.mock.calls[2][0]).toBe('/proxy2')
        expect(nativeInit.redirect).toBeUndefined()
        expect(nativeInit.headers).not.toHaveProperty('risu-redirect')
    })

    it('returns the server refusal for a redirect without retrying through another transport', async () => {
        const refusal = () => new Response('{"error":"redirect refused"}', { status: 502 })
        fetchMock.mockResolvedValueOnce(refusal()).mockResolvedValueOnce(refusal())
        const globalResult = await globalFetch(target, { method: 'GET', omitCredentials: true })
        expect(globalResult).toMatchObject({ ok: false, status: 502, data: { error: 'redirect refused' } })
        const nativeResult = await fetchNative(target, { method: 'GET', omitCredentials: true })
        expect(nativeResult.status).toBe(502)
        expect(await nativeResult.json()).toEqual({ error: 'redirect refused' })
        expect(fetchMock).toHaveBeenCalledTimes(2)
        expect(userScriptMock).not.toHaveBeenCalled()
        for (const [, init] of fetchMock.mock.calls) {
            expect((init?.headers as Record<string, string>)['risu-redirect']).toBe('manual')
        }
    })

    it('does not retry a proxy request after abort', async () => {
        const controller = new AbortController()
        fetchMock.mockImplementationOnce((_input: RequestInfo | URL, init?: RequestInit) => new Promise<Response>((_resolve, reject) => {
            init?.signal?.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')), { once: true })
        }))
        const request = fetchNative(target, { method: 'GET', omitCredentials: true, signal: controller.signal })
        await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledOnce())
        controller.abort()
        await expect(request).rejects.toMatchObject({ name: 'AbortError' })
        expect(fetchMock).toHaveBeenCalledOnce()
    })
})
