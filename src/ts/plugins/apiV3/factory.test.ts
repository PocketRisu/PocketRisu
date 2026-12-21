import { afterEach, describe, expect, test, vi } from 'vitest'
import { runInNewContext } from 'node:vm'
import { SandboxHost } from './factory'

// collectTransferables() checks `instanceof ImageBitmap`, which happy-dom lacks.
if (typeof ImageBitmap === 'undefined') vi.stubGlobal('ImageBitmap', class {})

// A host whose iframe is a stub: callbacks from the plugin come back as
// wrappers that post INVOKE_CALLBACK and wait for CALLBACK_RETURN, which a
// stub never sends — the state of a plugin that was unloaded mid-call.
function hostWithCallback() {
    const host = new SandboxHost({})
    const postMessage = vi.fn()
    ;(host as any).iframe = { contentWindow: { postMessage }, remove: vi.fn() }
    const [callback] = (host as any).deserializeArgs([{ __type: 'CALLBACK_REF', id: 'cb1' }])
    return { host, callback: callback as (...args: any[]) => Promise<unknown>, postMessage }
}

const unhandled: unknown[] = []
const onUnhandled = (reason: unknown) => { unhandled.push(reason) }

afterEach(() => {
    process.off('unhandledRejection', onUnhandled)
    unhandled.length = 0
})

test('a guest can detect optional root methods without breaking available methods', async () => {
    const methods = {
        _getPropertiesForInitialization: () => ({ list: ['version'], version: '3' }),
        _getAliases: () => ({}),
        available: () => 'called',
    }
    const iframe = document.createElement('iframe')
    const host = new SandboxHost(methods)
    const unload = host.run(iframe, `
        window.result = {
            available: typeof window.risuai.available,
            optional: typeof window.risuai.optional,
            inherited: typeof window.risuai.toString,
            value: await window.risuai.available(),
            version: window.risuai.version,
        };
        window.finish();
    `)
    try {
        const script = new DOMParser().parseFromString(iframe.srcdoc, 'text/html').querySelector('script')?.textContent ?? ''
        expect(script).toBeTruthy()
        const callbacks: ((event: unknown) => Promise<void>)[] = []
        const parent = {
            postMessage(request: { reqId: string, method: keyof typeof methods }) {
                const data = { type: 'RESPONSE', reqId: request.reqId, result: methods[request.method]() }
                for (const callback of callbacks) void callback({ source: parent, data, ports: [] })
            },
        }
        const guest = {
            parent,
            addEventListener: (_type: string, callback: (event: unknown) => Promise<void>) => callbacks.push(callback),
            postMessage: () => {},
            result: undefined,
            finish: () => {},
        }
        const finished = new Promise<void>(resolve => { guest.finish = resolve })
        runInNewContext(script!, {
            window: guest, document: { querySelector: () => null },
            console: { log: () => {}, error: () => {} },
            MessagePort, ImageBitmap, AbortSignal,
        })
        await finished
        expect(guest.result).toEqual({
            available: 'function', optional: 'undefined', inherited: 'undefined', value: 'called', version: '3',
        })
    } finally {
        unload()
    }
})

describe('SandboxHost.terminate', () => {
    test('rejects a callback still waiting on the iframe', async () => {
        const { host, callback, postMessage } = hostWithCallback()
        const call = callback('x')
        expect(postMessage).toHaveBeenCalledTimes(1)

        host.terminate()

        await expect(call).rejects.toThrow('Sandbox terminated')
    })

    test('fails a callback called after termination without posting it', async () => {
        const { host, callback, postMessage } = hostWithCallback()
        host.terminate()

        await expect(callback('x')).rejects.toThrow('Sandbox terminated')
        expect(postMessage).not.toHaveBeenCalled()
    })

    test('a call nobody awaits does not become an unhandled rejection', async () => {
        process.on('unhandledRejection', onUnhandled)
        const { host, callback } = hostWithCallback()

        callback('pending at terminate')
        host.terminate()
        callback('after terminate')
        await new Promise((r) => setTimeout(r, 10))

        expect(unhandled).toEqual([])
    })

    test('rejects and removes pending executeInIframe message listeners on terminate', async () => {
        const addSpy = vi.spyOn(window, 'addEventListener')
        const removeSpy = vi.spyOn(window, 'removeEventListener')
        const host = new SandboxHost({})
        const iframe = document.createElement('iframe')
        const contentWindow = { postMessage: vi.fn() }
        Object.defineProperty(iframe, 'contentWindow', { value: contentWindow })
        ;(host as any).iframe = iframe

        const execPromise = host.executeInIframe('1 + 1')
        const execHandlers = addSpy.mock.calls.filter(([type]) => type === 'message').map(([, fn]) => fn)
        expect(execHandlers.length).toBeGreaterThanOrEqual(1)

        host.terminate()
        await expect(execPromise).rejects.toThrow('Sandbox terminated')
        for (const handler of execHandlers) {
            expect(removeSpy).toHaveBeenCalledWith('message', handler)
        }
        await expect(host.executeInIframe('2 + 2')).rejects.toThrow('Sandbox terminated')
        addSpy.mockRestore()
        removeSpy.mockRestore()
    })
})

describe('SandboxHost security hardening', () => {
    function setupHost(apiFactory: Record<string, any>, userCode = '') {
        const host = new SandboxHost(apiFactory)
        const postMessage = vi.fn()
        const iframe = document.createElement('iframe')
        Object.defineProperty(iframe, 'contentWindow', {
            value: { postMessage },
            configurable: true,
        })
        const stop = host.run(iframe, userCode)
        return { host, iframe, postMessage, stop }
    }

    test('run() escapes </script tags inside userCode', () => {
        const { iframe, stop } = setupHost({}, 'console.log("</script><img src=x>")')
        try {
            expect(iframe.srcdoc).toContain('<\\/script><img src=x>')
            expect(iframe.srcdoc.match(/<\/script>/gi)).toHaveLength(1)
        } finally {
            stop()
        }
    })

    test('CALL_ROOT allows own methods and rejects inherited Object.prototype methods', async () => {
        const { host, iframe, postMessage, stop } = setupHost({ ping: () => 'pong' })
        try {
            const handler = (host as any).messageHandlerRef as (ev: any) => Promise<void>
            await handler({
                source: iframe.contentWindow,
                data: { type: 'CALL_ROOT', reqId: 'r-ok', method: 'ping', args: [] },
            })
            expect(postMessage).toHaveBeenLastCalledWith(
                expect.objectContaining({ type: 'RESPONSE', reqId: 'r-ok', result: 'pong' }),
                '*',
                [],
            )

            for (const method of ['toString', 'constructor']) {
                await handler({
                    source: iframe.contentWindow,
                    data: { type: 'CALL_ROOT', reqId: `r-${method}`, method, args: [] },
                })
                expect(postMessage).toHaveBeenLastCalledWith(
                    expect.objectContaining({
                        type: 'RESPONSE',
                        reqId: `r-${method}`,
                        error: expect.stringMatching(/not found/),
                    }),
                    '*',
                    [],
                )
            }
        } finally {
            stop()
        }
    })

    test('CALL_INSTANCE allows class prototype methods and blocks Object.prototype / meta properties', async () => {
        class Greeter {
            greet() {
                return 'hi'
            }
        }
        const { host, iframe, postMessage, stop } = setupHost({})
        try {
            ;(host as any).instanceRegistry.set('inst-1', new Greeter())
            const handler = (host as any).messageHandlerRef as (ev: any) => Promise<void>

            await handler({
                source: iframe.contentWindow,
                data: { type: 'CALL_INSTANCE', id: 'inst-1', reqId: 'i-ok', method: 'greet', args: [] },
            })
            expect(postMessage).toHaveBeenLastCalledWith(
                expect.objectContaining({ type: 'RESPONSE', reqId: 'i-ok', result: 'hi' }),
                '*',
                [],
            )

            for (const method of ['constructor', '__proto__', 'prototype', 'toString']) {
                await handler({
                    source: iframe.contentWindow,
                    data: { type: 'CALL_INSTANCE', id: 'inst-1', reqId: `i-${method}`, method, args: [] },
                })
                expect(postMessage).toHaveBeenLastCalledWith(
                    expect.objectContaining({
                        type: 'RESPONSE',
                        reqId: `i-${method}`,
                        error: expect.stringMatching(/is blocked/),
                    }),
                    '*',
                    [],
                )
            }
        } finally {
            stop()
        }
    })
})

describe('abort during a V3 stream', () => {
    test.each(['stream', 'plain', 'cancel', 'error'] as const)('host controller lifetime: %s', async mode => {
        let signal: AbortSignal
        const host = new SandboxHost({
            nativeFetch: ({ signal: received }) => {
                signal = received
                if (mode === 'plain') return true
                if (mode === 'stream') return new Response(new ReadableStream())
                return new ReadableStream({ start(c) { if (mode === 'error') c.error(new Error('failed')) } })
            },
        })
        const iframe = document.createElement('iframe')
        const postMessage = vi.fn()
        Object.defineProperty(iframe, 'contentWindow', { value: { postMessage } })
        const stop = host.run(iframe, '')
        const send = (data: unknown) => (host as any).messageHandlerRef({ source: iframe.contentWindow, data })
        try {
            await send({ type: 'CALL_ROOT', method: 'nativeFetch', reqId: 'fetch',
                args: [{ signal: { __type: 'ABORT_SIGNAL_REF', abortId: 'a' } }] })
            const [response, , ports] = postMessage.mock.calls[0]
            expect(response.error).toBeUndefined()
            if (mode === 'error' || mode === 'cancel') {
                ports[0].postMessage(mode === 'error' ? { pull: true } : { cancel: true })
                await vi.waitFor(() => expect((host as any).abortControllers.size).toBe(0))
            }
            await send({ type: 'ABORT_SIGNAL', abortId: 'a' })
            expect(signal.aborted).toBe(mode === 'stream')
            expect((host as any).abortControllers.size).toBe(0)
        } finally { stop() }
    })

    test('guest provider keeps its signal after returning a stream', async () => {
        const iframe = document.createElement('iframe')
        const host = new SandboxHost({ _getPropertiesForInitialization() {}, _getAliases() {}, addProvider() {} })
        const stop = host.run(iframe, `
            await window.risuai.addProvider(signal => {
                window.signal = signal;
                return { success: true, content: new ReadableStream() };
            });
        `)
        try {
            let dispatch: (data: any) => Promise<void>
            let registered: (id: string) => void
            const registration = new Promise<string>(resolve => { registered = resolve })
            let port: MessagePort
            const parent = {
                postMessage(data: any, _origin: string, ports: MessagePort[]) {
                    if (data.type === 'CALLBACK_RETURN') { port = ports[0]; return }
                    if (data.method === 'addProvider') registered(data.args[0].id)
                    void dispatch({ type: 'RESPONSE', reqId: data.reqId, result: { list: [] } })
                },
            }
            const guest = {
                parent, signal: null as AbortSignal | null,
                addEventListener(_type: string, cb: Function) {
                    dispatch = data => cb({ data, source: parent, ports: [] })
                },
            }
            const script = new DOMParser().parseFromString(iframe.srcdoc, 'text/html').querySelector('script')?.textContent
            expect(script).toBeTruthy()
            runInNewContext(script!, {
                window: guest, document: { querySelector: () => null },
                console, MessagePort, MessageChannel, ImageBitmap, ReadableStream, AbortController, AbortSignal,
            })
            const id = await registration
            await dispatch({ type: 'INVOKE_CALLBACK', id, reqId: 'cb', args: [{ __type: 'ABORT_SIGNAL_REF', abortId: 's' }] })
            await dispatch({ type: 'ABORT_SIGNAL', abortId: 's' })
            port.postMessage({ cancel: true })
            expect(guest.signal?.aborted).toBe(true)
        } finally { stop() }
    })
})

test('releases a call once after the last stream closes', async () => {
    const host = new SandboxHost({})
    const release = vi.fn()
    const ended = () => new ReadableStream({ start(controller) { controller.close() } })
    const { ports, cleanups } = (host as any).replaceStreamsWithPorts({ a: ended(), b: ended() }, release)
    try {
        for (const [i, port] of ports.entries()) {
            const done = new Promise(resolve => { port.onmessage = resolve })
            port.postMessage({ pull: true })
            await done
            expect(release).toHaveBeenCalledTimes(i)
        }
        for (const cleanup of cleanups) cleanup()
        expect(release).toHaveBeenCalledTimes(1)
    } finally { host.terminate() }
})

test('ignores postMessage events from non-opaque origins or malformed payloads', async () => {
    const ping = vi.fn(() => 'pong')
    const iframe = document.createElement('iframe')
    const host = new SandboxHost({ ping })
    const stop = host.run(iframe, '')
    const postMessage = vi.fn()
    Object.defineProperty(iframe, 'contentWindow', { value: { postMessage } })
    try {
        // Non-opaque origin (e.g., if sandboxed iframe navigated to an external origin) must be ignored
        window.dispatchEvent(new MessageEvent('message', {
            source: iframe.contentWindow,
            origin: 'https://evil.example',
            data: { type: 'CALL_ROOT', reqId: 'bad-origin', method: 'ping', args: [] },
        }))
        // Null/primitive data must not throw or dispatch
        window.dispatchEvent(new MessageEvent('message', {
            source: iframe.contentWindow,
            origin: 'null',
            data: null,
        }))
        await new Promise(resolve => setTimeout(resolve, 10))
        expect(ping).not.toHaveBeenCalled()
        expect(postMessage).not.toHaveBeenCalled()
    } finally { stop() }
})
