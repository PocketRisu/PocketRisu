// @vitest-environment happy-dom

import { beforeEach, describe, expect, test, vi } from 'vitest'

const fetchNative = vi.fn()
const openURL = vi.fn()
const alertInput = vi.fn()
const alertTOS = vi.fn(async () => false)

vi.mock('../../globalApi.svelte', () => ({
    fetchNative,
    openURL,
}))

vi.mock('../../alert', () => ({
    alertInput,
    alertTOS,
}))

const { MCPClient } = await import('./mcplib')

describe('MCPClient hardening', () => {
    beforeEach(() => {
        vi.clearAllMocks()
    })

    test('oauthLogin updates accessToken on HTTP 200 refresh and rejects HTTP 400/500', async () => {
        const client = new MCPClient('https://mcp.example.com/rpc')
        client.getRefreshToken = async () => ({
            clientId: 'cid',
            clientSecret: 'csec',
            refreshToken: 'rtok',
            tokenUrl: 'https://auth.example.com/token',
        })

        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({ access_token: 'fresh-token-123' }), {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
        }))
        await client.oauthLogin()
        expect(client.accessToken).toBe('fresh-token-123')
        expect(alertTOS).not.toHaveBeenCalled()

        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({ error: 'invalid_grant' }), {
            status: 400,
            headers: { 'Content-Type': 'application/json' },
        }))
        await expect(client.oauthLogin()).rejects.toThrow('400')
        expect(alertTOS).not.toHaveBeenCalled()

        fetchNative.mockResolvedValueOnce(new Response('Internal Error', { status: 500 }))
        await expect(client.oauthLogin()).rejects.toThrow('500')
    })

    test('handshake caps 401 retries to 1', async () => {
        const client = new MCPClient('https://mcp.example.com/rpc')
        const oauthSpy = vi.spyOn(client, 'oauthLogin').mockResolvedValue(undefined)
        fetchNative.mockImplementation(async () => new Response('{}', {
            status: 401,
            headers: { 'Content-Type': 'application/json' },
        }))

        await expect(client.handshake()).rejects.toThrow('401')
        expect(oauthSpy).toHaveBeenCalledTimes(1)
        expect(fetchNative).toHaveBeenCalledTimes(2)
    })

    test('handshake legacy SSE passes AbortController signal, resolves endpoint with new URL(), and cleans up on destroy', async () => {
        const client = new MCPClient('https://mcp.example.com/v1/sse')
        const enc = new TextEncoder()
        let capturedGetSignal: AbortSignal | undefined

        fetchNative.mockImplementation(async (url: string, init: RequestInit) => {
            if (init.method === 'POST' && url === 'https://mcp.example.com/v1/sse') {
                return new Response('{}', { status: 404, headers: { 'Content-Type': 'application/json' } })
            }
            if (init.method === 'GET') {
                capturedGetSignal = init.signal ?? undefined
                const sseBody = new ReadableStream<Uint8Array>({
                    start(controller) {
                        controller.enqueue(enc.encode('event: endpoint\ndata: messages?session=abc\n\n'))
                    },
                })
                return new Response(sseBody, {
                    status: 200,
                    headers: { 'Content-Type': 'text/event-stream' },
                })
            }
            if (init.method === 'POST' && url === 'https://mcp.example.com/v1/messages?session=abc') {
                const parsedBody = JSON.parse(String(init.body))
                if (parsedBody.method === 'initialize') {
                    // Dispatch SSE response asynchronously as legacy SSE servers do
                    queueMicrotask(() => {
                        document.dispatchEvent(new CustomEvent('mcp-sse', {
                            detail: {
                                mcpClientObjectId: client.mcpClientObjectId,
                                data: {
                                    jsonrpc: '2.0',
                                    id: parsedBody.id,
                                    result: {
                                        protocolVersion: '2024-11-05',
                                        capabilities: {},
                                        serverInfo: { name: 'srv', version: '1.0' },
                                    },
                                },
                            },
                        }))
                    })
                }
                return new Response('', { status: 202 })
            }
            return new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } })
        })

        const serverInfo = await client.handshake()
        expect(serverInfo.serverInfo.name).toBe('srv')
        expect(client.sseEndpoint).toBe('https://mcp.example.com/v1/messages?session=abc')
        expect(capturedGetSignal).toBeInstanceOf(AbortSignal)
        expect(capturedGetSignal!.aborted).toBe(false)

        client.destroy()
        expect(capturedGetSignal!.aborted).toBe(true)
    })

    test('connectSSE catches AbortError cleanly and cancels/releases reader', async () => {
        const client = new MCPClient('https://mcp.example.com/sse')
        const ac = new AbortController()
        const stream = new ReadableStream<Uint8Array>({
            pull() {
                if (ac.signal.aborted) {
                    return Promise.reject(new DOMException('Aborted', 'AbortError'))
                }
                return new Promise((_, reject) => {
                    ac.signal.addEventListener('abort', () => {
                        reject(new DOMException('Aborted', 'AbortError'))
                    }, { once: true })
                })
            },
        })

        const p = client.connectSSE(stream, ac)
        await Promise.resolve()
        ac.abort()
        await expect(p).resolves.toBeUndefined()
        expect(stream.locked).toBe(false)

        let cancelCalled = false
        const mockReader = {
            read: vi.fn().mockRejectedValue(new DOMException('Aborted', 'AbortError')),
            cancel: vi.fn(async () => { cancelCalled = true }),
            releaseLock: vi.fn(),
        }
        const mockStream = {
            getReader: () => mockReader,
        } as unknown as ReadableStream<Uint8Array>

        await expect(client.connectSSE(mockStream, ac)).resolves.toBeUndefined()
        expect(cancelCalled).toBe(true)
        expect(mockReader.releaseLock).toHaveBeenCalledTimes(1)
    })

    test('customTransport handles responses, notifications, send errors, and timeouts with listener cleanup', async () => {
        const listeners = new Set<(msg: any) => void>()
        const transport = {
            addListener: vi.fn((fn: (msg: any) => void) => { listeners.add(fn) }),
            removeListener: vi.fn((fn: (msg: any) => void) => { listeners.delete(fn) }),
            send: vi.fn(),
        }
        const client = new MCPClient('custom://local')
        client.customTransport = transport as any

        // Matching response resolves and cleans up listener
        transport.send.mockImplementationOnce(async (msg: any) => {
            queueMicrotask(() => {
                for (const fn of [...listeners]) {
                    fn({ jsonrpc: '2.0', id: 'other-id', result: { wrong: true } })
                    fn({ jsonrpc: '2.0', id: msg.id, result: { ok: true } })
                }
            })
        })
        const okRes = await client.request('ping', undefined, { id: 'req-1' })
        expect(okRes.rpc.result).toEqual({ ok: true })
        expect(listeners.size).toBe(0)
        expect(transport.removeListener).toHaveBeenCalledTimes(1)

        // Notification sends without registering a listener and resolves immediately
        transport.addListener.mockClear()
        transport.send.mockResolvedValueOnce(undefined)
        const notifRes = await client.request('notifications/initialized', undefined, { notifications: true })
        expect(notifRes.http.status).toBe(200)
        expect(transport.addListener).not.toHaveBeenCalled()
        expect(transport.send).toHaveBeenCalledTimes(2)
        expect(listeners.size).toBe(0)

        // Rejected send rejects request and removes listener
        transport.removeListener.mockClear()
        transport.send.mockRejectedValueOnce(new Error('transport down'))
        await expect(client.request('ping', undefined, { id: 'req-err' })).rejects.toThrow('transport down')
        expect(listeners.size).toBe(0)
        expect(transport.removeListener).toHaveBeenCalledTimes(1)

        // Unresponsive transport rejects on timeoutMs and removes listener
        transport.removeListener.mockClear()
        transport.send.mockResolvedValueOnce(undefined)
        await expect(client.request('ping', undefined, { id: 'req-timeout', timeoutMs: 25 }))
            .rejects.toThrow(/timed out/i)
        expect(listeners.size).toBe(0)
        expect(transport.removeListener).toHaveBeenCalledTimes(1)
    })
})
