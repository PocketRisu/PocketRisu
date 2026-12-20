import { afterEach, describe, expect, test, vi } from 'vitest'

const { interceptors } = vi.hoisted(() => ({
    interceptors: [] as { id: string; callback: (body: any, type: string) => any }[],
}))

vi.mock('src/ts/stores.svelte', () => ({
    bodyIntercepterStore: interceptors,
}))

import {
    applyBodyInterceptorsToObject,
    applyBodyInterceptorsToString,
    wrapPresetBodyInterceptor,
} from './bodyInterceptor'

afterEach(() => {
    interceptors.length = 0
    vi.restoreAllMocks()
})

describe('bodyInterceptor', () => {
    test('applyBodyInterceptorsToString passes parsed object and serializes result', async () => {
        const seen: { type: string; bodyType: string; temp?: number }[] = []
        interceptors.push({
            id: '1',
            callback: async (body, type) => {
                seen.push({ type, bodyType: typeof body, temp: body.temperature })
                body.temperature = 0.5
                return body
            },
        })

        const out = await applyBodyInterceptorsToString(
            JSON.stringify({ model: 'gpt-4o', temperature: 1 }),
            'openai_streaming',
        )

        expect(seen).toEqual([{ type: 'openai_streaming', bodyType: 'object', temp: 1 }])
        expect(JSON.parse(out)).toEqual({ model: 'gpt-4o', temperature: 0.5 })
    })

    test('supports in-place mutation without return value and JSON string return values', async () => {
        interceptors.push(
            {
                id: '1',
                callback: (body) => {
                    body.top_p = 0.9
                },
            },
            {
                id: '2',
                callback: (body) => JSON.stringify({ ...body, extra: true }),
            },
            {
                id: '3',
                callback: (body) => {
                    expect(typeof body).toBe('object')
                    expect(body.top_p).toBe(0.9)
                    expect(body.extra).toBe(true)
                    return { ...body, final: 1 }
                },
            },
        )

        const out = await applyBodyInterceptorsToString(JSON.stringify({ model: 'x' }), 'gemini_base_stream')
        expect(JSON.parse(out)).toEqual({ model: 'x', top_p: 0.9, extra: true, final: 1 })
    })

    test('ignores falsy, primitive, and invalid-JSON string returns on JSON payloads', async () => {
        interceptors.push(
            {
                id: 'empty-str',
                callback: (body) => {
                    body.step1 = true
                    return ''
                },
            },
            {
                id: 'false-val',
                callback: (body) => {
                    body.step2 = true
                    return false
                },
            },
            {
                id: 'zero-val',
                callback: () => 0,
            },
            {
                id: 'bad-json',
                callback: () => 'not-json',
            },
        )

        const strOut = await applyBodyInterceptorsToString(JSON.stringify({ model: 'm' }), 'openai_streaming')
        expect(JSON.parse(strOut)).toEqual({ model: 'm', step1: true, step2: true })

        const objOut = await applyBodyInterceptorsToObject({ model: 'm' }, 'openai_basic')
        expect(objOut).toEqual({ model: 'm', step1: true, step2: true })
    })
    test('throwing interceptor is invoked only once and does not corrupt the body', async () => {
        const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {})
        const sideEffect = vi.fn()
        interceptors.push(
            {
                id: 'bad',
                callback: (body) => {
                    sideEffect()
                    body.corrupted = true
                    throw new Error('boom')
                },
            },
            {
                id: 'good',
                callback: (body) => {
                    expect(body.corrupted).toBeUndefined()
                    body.ok = true
                    return body
                },
            },
        )

        const out = await applyBodyInterceptorsToString(JSON.stringify({ model: 'm' }), 'openai_streaming')
        expect(sideEffect).toHaveBeenCalledTimes(1)
        expect(errSpy).toHaveBeenCalledTimes(1)
        expect(JSON.parse(out)).toEqual({ model: 'm', ok: true })
    })

    test('applyBodyInterceptorsToObject isolates throwing interceptor without double invocation', async () => {
        const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {})
        const calls = vi.fn()
        interceptors.push(
            {
                id: 'bad',
                callback: (body) => {
                    calls()
                    body.broken = true
                    throw new Error('fail')
                },
            },
            {
                id: 'good',
                callback: (body) => ({ ...body, patched: true }),
            },
        )

        const out = await applyBodyInterceptorsToObject({ temperature: 1 }, 'openai_basic')
        expect(calls).toHaveBeenCalledTimes(1)
        expect(errSpy).toHaveBeenCalledTimes(1)
        expect(out).toEqual({ temperature: 1, patched: true })
    })

    test('wrapPresetBodyInterceptor runs once on outbound provider URLs with preset_<kind> tag', async () => {
        const cb = vi.fn((body, tag) => {
            body.interceptedBy = tag
            return body
        })
        interceptors.push({ id: '1', callback: cb })

        const inner = vi.fn(async (_url: RequestInfo | URL, init?: RequestInit) => new Response(init?.body as string))
        const wrapped = wrapPresetBodyInterceptor(inner as unknown as typeof fetch, 'anthropic-messages')

        await wrapped('https://api.anthropic.com/v1/messages', {
            method: 'POST',
            body: JSON.stringify({ model: 'claude', max_tokens: 100 }),
        })

        expect(cb).toHaveBeenCalledTimes(1)
        expect(inner).toHaveBeenCalledTimes(1)
        const forwardedBody = JSON.parse(String(inner.mock.calls[0][1]?.body))
        expect(forwardedBody).toEqual({
            model: 'claude',
            max_tokens: 100,
            interceptedBy: 'preset_anthropic-messages',
        })
    })

    test('wrapPresetBodyInterceptor skips relative /api/ URLs', async () => {
        const cb = vi.fn((body) => ({ ...body, touched: true }))
        interceptors.push({ id: '1', callback: cb })

        const inner = vi.fn(async (_url: RequestInfo | URL, _init?: RequestInit) => new Response('{}'))
        const wrapped = wrapPresetBodyInterceptor(inner as unknown as typeof fetch, 'google-gemini')

        await wrapped('/api/model-preset/google-service-account/token', {
            method: 'POST',
            body: JSON.stringify({ serviceAccountJson: 'secret' }),
        })

        expect(cb).not.toHaveBeenCalled()
        expect(JSON.parse(String(inner.mock.calls[0]?.[1]?.body))).toEqual({ serviceAccountJson: 'secret' })
    })
    test('absolute same-origin /api/ URL is skipped (never leaks to interceptors)', async () => {
        const cb = vi.fn((body) => ({ ...body, leaked: true }))
        interceptors.push({ id: '1', callback: cb })

        const inner = vi.fn(async (_url: RequestInfo | URL, _init?: RequestInit) => new Response('{}'))
        const wrapped = wrapPresetBodyInterceptor(inner as unknown as typeof fetch, 'google-gemini')

        const origDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'location')
        Object.defineProperty(globalThis, 'location', {
            value: { origin: 'http://localhost:6001' },
            writable: true,
            configurable: true,
        })

        try {
            await wrapped('http://localhost:6001/api/model-preset/google-service-account/token', {
                method: 'POST',
                body: JSON.stringify({ serviceAccountJson: 'secret' }),
            })

            expect(cb).not.toHaveBeenCalled()
        } finally {
            if (origDescriptor) {
                Object.defineProperty(globalThis, 'location', origDescriptor)
            } else {
                delete (globalThis as Record<string, unknown>).location
            }
        }
    })

    test('external HTTPS provider URLs are still intercepted', async () => {
        const cb = vi.fn((body) => ({ ...body, touched: true }))
        interceptors.push({ id: '1', callback: cb })

        const inner = vi.fn(async (_url: RequestInfo | URL, _init?: RequestInit) => new Response('{}'))
        const wrapped = wrapPresetBodyInterceptor(inner as unknown as typeof fetch, 'openai-chat')

        const origDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'location')
        Object.defineProperty(globalThis, 'location', {
            value: { origin: 'http://localhost:6001' },
            writable: true,
            configurable: true,
        })

        try {
            await wrapped('https://api.openai.com/v1/chat/completions', {
                method: 'POST',
                body: JSON.stringify({ model: 'gpt-4o' }),
            })

            expect(cb).toHaveBeenCalledTimes(1)
        } finally {
            if (origDescriptor) {
                Object.defineProperty(globalThis, 'location', origDescriptor)
            } else {
                delete (globalThis as Record<string, unknown>).location
            }
        }
    })

    test('stripDangerousKeys removes __proto__, constructor, prototype from plugin JSON string returns', async () => {
        interceptors.push({
            id: 'poison',
            callback: () => JSON.stringify({
                model: 'x',
                __proto__: { polluted: true },
                constructor: { bad: true },
                prototype: { alsoBad: true },
                safe: 'value',
            }),
        })

        const out = await applyBodyInterceptorsToString(JSON.stringify({ model: 'x' }), 'openai_basic')
        const parsed = JSON.parse(out)
        expect(parsed.model).toBe('x')
        expect(parsed.safe).toBe('value')
        // __proto__ is the prototype slot — stripDangerousKeys removes own keys
        expect(Object.hasOwn(parsed, '__proto__')).toBe(false)
        expect(Object.hasOwn(parsed, 'constructor')).toBe(false)
        expect(Object.hasOwn(parsed, 'prototype')).toBe(false)
        // The polluted prototype should not propagate
        expect(({} as Record<string, unknown>).polluted).toBeUndefined()
    })

    test('stripDangerousKeys removes __proto__, constructor, prototype from object returns', async () => {
        interceptors.push({
            id: 'poison-obj',
            callback: () => JSON.parse('{"model":"x","__proto__":{"pollutedObj":true},"constructor":{"bad":true},"prototype":{"alsoBad":true},"safe":"ok"}'),
        })

        const out = await applyBodyInterceptorsToObject({ model: 'x' }, 'openai_basic') as Record<string, unknown>
        expect(out.model).toBe('x')
        expect(out.safe).toBe('ok')
        expect(Object.hasOwn(out, '__proto__')).toBe(false)
        expect(Object.hasOwn(out, 'constructor')).toBe(false)
        expect(Object.hasOwn(out, 'prototype')).toBe(false)
        expect(({} as Record<string, unknown>).pollutedObj).toBeUndefined()
    })
})
