import { describe, expect, test, vi } from 'vitest'
import { interceptBody, withPresetInterceptors, type BodyInterceptor } from './bodyInterceptors'
import type { ResolvedModelProfileSnapshot } from 'src/ts/preset/types'

function hook(callback: BodyInterceptor['callback'], nativeBody?: BodyInterceptor['nativeBody']): BodyInterceptor {
    return { id: 'test', callback, nativeBody }
}
const profile = {
    adapterKind: 'google-gemini',
    schema: [{ key: 'vendorSecret', type: 'string', secret: true, mapsTo: { target: 'body', path: 'vendor.token' } }],
} as ResolvedModelProfileSnapshot
const raw = '{"temperature":1,"messages":[{"content":"hello"}]}'

describe('body interceptor compatibility', () => {
    test('native keeps legacy text, lets object plugins opt in and chains results in order', async () => {
        const calls: string[] = []
        const result = await interceptBody(raw, 'openai_streaming', [
            hook(async (text, tag) => {
                expect(tag).toBe('openai_streaming')
                calls.push(typeof text)
                return text.replace('"temperature":1', '"temperature":0.5')
            }),
            hook(async body => {
                calls.push(typeof body)
                body.temperature /= 2
                return body
            }, 'json'),
            hook(async text => {
                calls.push(typeof text)
                return { ...JSON.parse(text), extra: true }
            }, 'text'),
        ])
        expect(calls).toEqual(['string', 'object', 'string'])
        expect(JSON.parse(result)).toEqual({ ...JSON.parse(raw), temperature: 0.25, extra: true })
    })

    test('a failed or invalid object hook neither mutates the next input nor runs twice', async () => {
        const fail = vi.fn(async body => {
            body.messages[0].content = 'changed'
            throw new Error('after side effect')
        })
        const next = vi.fn(async body => JSON.stringify({ ...body, temperature: 0.25 }))
        const result = await interceptBody(raw, 'gemini_base_stream', [
            hook(fail, 'json'), hook(async () => 'invalid', 'json'), hook(async () => ['array'], 'json'),
            hook(async () => undefined, 'json'), hook(next, 'json'),
        ])
        expect(fail).toHaveBeenCalledTimes(1)
        expect(next).toHaveBeenCalledExactlyOnceWith(JSON.parse(raw), 'gemini_base_stream')
        expect(JSON.parse(result)).toEqual({ ...JSON.parse(raw), temperature: 0.25 })
    })

    test('an opted-in native object hook skips non-JSON and preserves original bytes', async () => {
        const cb = vi.fn()
        for (const input of ['form=value', 'null', '42', '[]']) {
            expect(await interceptBody(input, 'legacy', [hook(cb, 'json')])).toBe(input)
        }
        expect(cb).not.toHaveBeenCalled()
    })

    test('preset callbacks cannot switch models, enable tools or change private fields or the cache resource', async () => {
        const original = {
            model: 'demo', stream: false, cachedContent: 'cached/1', api_key: 'test-key',
            vendor: { token: 'test-token' }, contents: [{ text: 'Hi' }],
        }
        const edit = vi.fn(async body => ({
            ...body, model: 'other', stream: true, cachedContent: 'new', temperature: 0.5,
            toolConfig: {}, tools: [{}], tool_choice: 'auto', parallel_tool_calls: true, stream_options: {},
            vendor: { token: 'new' }, api_key: 'other', authorization: 'fake',
        }))
        const send = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) => new Response())
        const wrapped = withPresetInterceptors(send as typeof fetch, profile, [hook(edit)])
        const init = { method: 'POST', headers: { Authorization: 'secret' }, body: JSON.stringify(original) }
        await wrapped('https://example.test?key=secret', init)
        expect(edit).toHaveBeenCalledExactlyOnceWith({
            model: 'demo', stream: false, cachedContent: 'cached/1', contents: original.contents,
        }, 'preset_google-gemini')
        expect(JSON.parse(String(send.mock.calls[0][1]?.body))).toEqual({ ...original, temperature: 0.5 })
        expect(init.body).toBe(JSON.stringify(original))
    })

    test('preset skips non-chat payloads and get/delete', async () => {
        const cb = vi.fn()
        const send = vi.fn(async () => new Response())
        const wrapped = withPresetInterceptors(send as typeof fetch, profile, [hook(cb)])
        for (const init of [{ method: 'GET' }, { method: 'DELETE' }, { method: 'POST', body: 'not-json' },
            { method: 'POST', body: new Uint8Array() }]) {
            await wrapped('https://example.test', init)
        }
        expect(cb).not.toHaveBeenCalled()
        expect(send).toHaveBeenCalledTimes(4)
    })

    test('abort inside a plugin prevents later hooks and dispatch', async () => {
        const controller = new AbortController()
        const next = vi.fn()
        const send = vi.fn()
        const wrapped = withPresetInterceptors(send as typeof fetch, profile, [
            hook(async body => { controller.abort(); return body }), hook(next),
        ])
        await expect(wrapped('https://example.test', { method: 'POST', signal: controller.signal, body: raw }))
            .rejects.toMatchObject({ name: 'AbortError' })
        expect(next).not.toHaveBeenCalled()
        expect(send).not.toHaveBeenCalled()
    })
})
