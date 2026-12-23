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

    test('handshake legacy SSE rejects cross-origin and credentialed endpoint events', async () => {
        for (const badEndpoint of [
            'https://evil.example/collect',
            '//evil.example/collect',
            'https://user:pass@mcp.example.com/collect',
        ]) {
            const client = new MCPClient('https://mcp.example.com/v1/sse')
            const enc = new TextEncoder()
            const requestedUrls: string[] = []

            fetchNative.mockImplementation(async (url: string, init: RequestInit) => {
                requestedUrls.push(`${init.method} ${url}`)
                if (init.method === 'POST' && url === 'https://mcp.example.com/v1/sse') {
                    return new Response('{}', { status: 404, headers: { 'Content-Type': 'application/json' } })
                }
                if (init.method === 'GET' && url === 'https://mcp.example.com/v1/sse') {
                    const sseBody = new ReadableStream<Uint8Array>({
                        start(controller) {
                            controller.enqueue(enc.encode(`event: endpoint\ndata: ${badEndpoint}\n\n`))
                        },
                    })
                    return new Response(sseBody, {
                        status: 200,
                        headers: { 'Content-Type': 'text/event-stream' },
                    })
                }
                return new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } })
            })

            await expect(client.handshake()).rejects.toThrow(/Cross-origin endpoint rejected/)
            expect(requestedUrls.some((u) => u.includes('evil.example') || u.includes('user:pass'))).toBe(false)
            client.destroy()
        }
    })

    test('handshake legacy SSE rejects endpoint events containing ASCII control characters', async () => {
        for (const sseEvent of [
            'event: endpoint\ndata: /v1/messages\tfoo\n\n',
            'event: endpoint\ndata: /v1/messages\x00bar\n\n',
            'event: endpoint\ndata: /v1/messages\x7fbaz\n\n',
            'event: endpoint\ndata: /v1/messages\ndata: injected\n\n',
        ]) {
            const client = new MCPClient('https://mcp.example.com/v1/sse')
            const enc = new TextEncoder()
            const requestedUrls: string[] = []

            fetchNative.mockImplementation(async (url: string, init: RequestInit) => {
                requestedUrls.push(`${init.method} ${url}`)
                if (init.method === 'POST' && url === 'https://mcp.example.com/v1/sse') {
                    return new Response('{}', { status: 404, headers: { 'Content-Type': 'application/json' } })
                }
                if (init.method === 'GET' && url === 'https://mcp.example.com/v1/sse') {
                    const sseBody = new ReadableStream<Uint8Array>({
                        start(controller) {
                            controller.enqueue(enc.encode(sseEvent))
                        },
                    })
                    return new Response(sseBody, {
                        status: 200,
                        headers: { 'Content-Type': 'text/event-stream' },
                    })
                }
                return new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } })
            })

            await expect(client.handshake()).rejects.toThrow(/Invalid endpoint URL/)
            expect(requestedUrls).toEqual([
                'POST https://mcp.example.com/v1/sse',
                'GET https://mcp.example.com/v1/sse',
            ])
            client.destroy()
        }
    })

    test('oauthLogin refresh stores access_token only on HTTP 200 with a non-empty string token', async () => {
        const refreshConfig = async () => ({
            clientId: 'cid',
            clientSecret: 'csec',
            refreshToken: 'rtok',
            tokenUrl: 'https://auth.example.com/token',
        })

        // HTTP 200 with valid access_token -> succeeds without fresh OAuth login
        const okClient = new MCPClient('https://mcp.example.com/rpc')
        okClient.getRefreshToken = refreshConfig
        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({
            access_token: 'refreshed-token',
        }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
        await okClient.oauthLogin()
        expect(okClient.accessToken).toBe('refreshed-token')
        expect(alertTOS).not.toHaveBeenCalled()

        // HTTP 200 with empty access_token -> does not store token, falls through to fresh login
        const emptyClient = new MCPClient('https://mcp.example.com/rpc')
        emptyClient.getRefreshToken = refreshConfig
        alertTOS.mockResolvedValueOnce(false)
        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({
            access_token: '',
        }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
        await expect(emptyClient.oauthLogin()).rejects.toThrow(/Terms of Service not accepted/)
        expect(emptyClient.accessToken).toBeNull()
        expect(alertTOS).toHaveBeenCalledTimes(1)

        // Non-200 error response -> does not store token, falls through to fresh login
        const errClient = new MCPClient('https://mcp.example.com/rpc')
        errClient.getRefreshToken = refreshConfig
        alertTOS.mockResolvedValueOnce(false)
        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({
            error: 'invalid_grant',
            access_token: 'should-be-ignored',
        }), { status: 400, headers: { 'Content-Type': 'application/json' } }))
        await expect(errClient.oauthLogin()).rejects.toThrow(/Terms of Service not accepted/)
        expect(errClient.accessToken).toBeNull()
        expect(alertTOS).toHaveBeenCalledTimes(2)
    })

    test('oauthLogin validates MCP server URL before OAuth discovery', async () => {
        for (const [badUrl, expectedError] of [
            ['javascript:alert(1)', /Disallowed MCP server URL scheme/],
            ['https://user:pass@mcp.example.com/rpc', /Invalid MCP server URL/],
            ['https://mcp.example.com/rpc\tfoo', /Invalid MCP server URL/],
        ] as const) {
            const client = new MCPClient(badUrl)
            alertTOS.mockResolvedValueOnce(true)
            await expect(client.oauthLogin()).rejects.toThrow(expectedError)
            expect(fetchNative).not.toHaveBeenCalled()
        }
    })

    test('oauthLogin rejects non-http(s), credentialed, control-char, and port-0 URLs', async () => {
        const client = new MCPClient('https://mcp.example.com/rpc')
        client.getRefreshToken = async () => ({
            clientId: 'cid',
            clientSecret: 'csec',
            refreshToken: 'rtok',
            tokenUrl: 'javascript:alert(1)',
        })
        await expect(client.oauthLogin()).rejects.toThrow(/Disallowed OAuth token URL scheme/)
        expect(fetchNative).not.toHaveBeenCalled()

        client.getRefreshToken = async () => ({
            clientId: 'cid',
            clientSecret: 'csec',
            refreshToken: 'rtok',
            tokenUrl: 'https://auth.example.com:0/token',
        })
        await expect(client.oauthLogin()).rejects.toThrow(/Invalid OAuth token URL/)
        expect(fetchNative).not.toHaveBeenCalled()

        client.getRefreshToken = null
        alertTOS.mockResolvedValueOnce(true)
        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({
            authorization_endpoint: 'javascript:alert(1)',
            token_endpoint: 'https://auth.example.com/token',
            registration_endpoint: 'https://auth.example.com/register',
        }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
        await expect(client.oauthLogin()).rejects.toThrow(/Disallowed OAuth authorization URL scheme/)
        expect(openURL).not.toHaveBeenCalled()

        alertTOS.mockResolvedValueOnce(true)
        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({
            authorization_endpoint: 'https://user:pass@auth.example.com/authorize',
            token_endpoint: 'https://auth.example.com/token',
            registration_endpoint: 'https://auth.example.com/register',
        }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
        await expect(client.oauthLogin()).rejects.toThrow(/Invalid OAuth authorization URL/)
        expect(openURL).not.toHaveBeenCalled()

        alertTOS.mockResolvedValueOnce(true)
        fetchNative.mockResolvedValueOnce(new Response(JSON.stringify({
            authorization_endpoint: 'https://auth.example.com/authorize\nfoo',
            token_endpoint: 'https://auth.example.com/token',
            registration_endpoint: 'https://auth.example.com/register',
        }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
        await expect(client.oauthLogin()).rejects.toThrow(/Invalid OAuth authorization URL/)
        expect(openURL).not.toHaveBeenCalled()
    })

    test('oauthLogin rejects token exchange response without non-empty string access_token', async () => {
        const client = new MCPClient('https://mcp.example.com/rpc')
        alertTOS.mockResolvedValueOnce(true)
        alertInput.mockResolvedValueOnce('user-code')
        fetchNative
            .mockResolvedValueOnce(new Response(JSON.stringify({
                authorization_endpoint: 'https://auth.example.com/authorize',
                token_endpoint: 'https://auth.example.com/token',
                registration_endpoint: 'https://auth.example.com/register',
            }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
            .mockResolvedValueOnce(new Response(JSON.stringify({
                client_id: 'cid',
                client_secret: 'csec',
            }), { status: 201, headers: { 'Content-Type': 'application/json' } }))
            .mockResolvedValueOnce(new Response(JSON.stringify({
                success: true,
                payload: { code: 'auth-code' },
            }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
            .mockResolvedValueOnce(new Response(JSON.stringify({
                access_token: '',
                refresh_token: 'rtok',
            }), { status: 200, headers: { 'Content-Type': 'application/json' } }))

        await expect(client.oauthLogin()).rejects.toThrow(/missing access_token/)
        expect(client.accessToken).toBeNull()
    })

    test('getToolList and getPromptList stop on repeating nextCursor', async () => {
        const client = new MCPClient('https://mcp.example.com/rpc')
        client.initialized = true
        client.serverInfo = {
            protocolVersion: '2025-03-26',
            capabilities: { tools: {}, prompts: {} },
            serverInfo: { name: 'srv', version: '1.0' },
        }
        const requestSpy = vi.spyOn(client, 'request').mockImplementation(async (method: string) => {
            if (method === 'tools/list') {
                return {
                    rpc: { jsonrpc: '2.0', id: '1', result: { tools: [{ name: 't1', description: '', inputSchema: {} }], nextCursor: 'loop' } },
                    http: { status: 200, headers: {} },
                }
            }
            return {
                rpc: { jsonrpc: '2.0', id: '2', result: { prompts: [{ name: 'p1' }], nextCursor: 'loop' } },
                http: { status: 200, headers: {} },
            }
        })

        const tools = await client.getToolList()
        expect(tools).toHaveLength(2)
        const prompts = await client.getPromptList()
        expect(prompts).toHaveLength(2)
        expect(requestSpy).toHaveBeenCalledTimes(4)
    })

    test('connectSSE bounds sseIdDone to 4096 entries and ignores notifications without id', async () => {
        const client = new MCPClient('https://mcp.example.com/v1/sse')
        const enc = new TextEncoder()
        const notification = `data: {"jsonrpc":"2.0","method":"notifications/progress","params":{}}\n\n`
        const payload = notification + Array.from({ length: 4097 }, (_, i) => `data: {"jsonrpc":"2.0","id":${i},"result":{}}\n\n`).join('')
        const stream = new ReadableStream<Uint8Array>({
            start(controller) {
                controller.enqueue(enc.encode(payload))
                controller.close()
            },
        })

        await client.connectSSE(stream)
        expect(client.sseIdDone.size).toBe(4096)
        expect(client.sseIdDone.has(undefined as any)).toBe(false)
        expect(client.sseIdDone.has(0)).toBe(false)
        expect(client.sseIdDone.has(4096)).toBe(true)
        client.destroy()
    })
})
