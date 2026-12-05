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
        const script = iframe.srcdoc.match(/<script[^>]*>([\s\S]*?)<\/script>/)?.[1]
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
})
