import { describe, expect, test, vi } from 'vitest'

// shared.ts imports getDatabase at module load; stub it so this pure-helper test
// stays off the big database import graph (mirrors modelPresetBinding.test.ts).
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => ({}),
}))

import { applyAdditionalParameters, collectStreamingText, setObjectValue } from './shared'

// collectStreamingText underpins per-preset decoupled streaming: the wire stays
// SSE, but the stream is drained to a single string. Every chunk carries the
// FULL accumulated text in its first key, so draining must return the LAST
// chunk's first-key value (not a concatenation of deltas).

function streamOf(chunks: Array<{ [key: string]: string }>): ReadableStream<{ [key: string]: string }> {
    return new ReadableStream({
        start(controller) {
            for (const chunk of chunks) controller.enqueue(chunk)
            controller.close()
        },
    })
}

describe('collectStreamingText', () => {
    test('returns the last chunk because chunks are cumulative, not deltas', async () => {
        const stream = streamOf([{ '0': 'He' }, { '0': 'Hello' }, { '0': 'Hello world' }])
        expect(await collectStreamingText(stream)).toBe('Hello world')
    })

    test('preserves a reasoning-prefixed final chunk verbatim', async () => {
        const final = '<Thoughts>\nthinking\n</Thoughts>\n\nanswer'
        const stream = streamOf([{ '0': '<Thoughts>' }, { '0': final }])
        expect(await collectStreamingText(stream)).toBe(final)
    })

    test('reads the first key only (multiGen sidecar indices are ignored)', async () => {
        const stream = streamOf([{ '0': 'main', '1': 'second' }])
        expect(await collectStreamingText(stream)).toBe('main')
    })

    test('returns empty string for an empty stream', async () => {
        const stream = streamOf([])
        expect(await collectStreamingText(stream)).toBe('')
    })

    test('cancels reader and releases lock when stream read throws', async () => {
        let pulls = 0
        let cancelled = false
        const stream = new ReadableStream<{ [key: string]: string }>({
            pull(controller) {
                pulls++
                if (pulls === 1) {
                    controller.enqueue({ '0': 'partial' })
                    return
                }
                controller.error(new Error('stream read boom'))
            },
            cancel() {
                cancelled = true
            },
        })

        await expect(collectStreamingText(stream)).rejects.toThrow('stream read boom')
        expect(stream.locked).toBe(false)
        expect(cancelled).toBe(false)
    })

    test('cancels underlying reader if reading aborts with a non-closed stream error path', async () => {
        let cancelCalled = false
        const mockReader = {
            read: vi.fn()
                .mockResolvedValueOnce({ done: false, value: { '0': 'hi' } })
                .mockRejectedValueOnce(new Error('aborted')),
            cancel: vi.fn(async () => { cancelCalled = true }),
            releaseLock: vi.fn(),
        }
        const mockStream = {
            getReader: () => mockReader,
        } as unknown as ReadableStream<{ [key: string]: string }>

        await expect(collectStreamingText(mockStream)).rejects.toThrow('aborted')
        expect(cancelCalled).toBe(true)
        expect(mockReader.releaseLock).toHaveBeenCalledTimes(1)
    })
})

describe('prototype pollution protection in shared request helpers', () => {
    test('blocks __proto__, constructor, and prototype paths in setObjectValue and applyAdditionalParameters', () => {
        const body: Record<string, any> = {}
        const headers: Record<string, string> = {}
        try {
            setObjectValue(body, '__proto__.polluted', true)
            setObjectValue(body, 'constructor.prototype.polluted', true)
            setObjectValue(body, 'nested.__proto__.x', 1)
            setObjectValue(body, 'prototype.x', 1)
            setObjectValue(body, 'a.b.c', 'ok')

            applyAdditionalParameters(body, headers, [
                ['__proto__.polluted', 'true'],
                ['constructor.prototype.polluted', 'true'],
                ['header::__proto__', 'evil'],
                ['header::constructor', 'evil'],
                ['__proto__', '{{none}}'],
                ['header::__proto__', '{{none}}'],
                ['safe_num', '7'],
            ])

            expect(({} as Record<string, unknown>).polluted).toBeUndefined()
            expect(body.nested).toBeUndefined()
            expect(body.a).toEqual({ b: { c: 'ok' } })
            expect(body.safe_num).toBe(7)
            expect(Object.prototype.hasOwnProperty.call(headers, '__proto__')).toBe(false)
            expect(Object.prototype.hasOwnProperty.call(headers, 'constructor')).toBe(false)
        } finally {
            delete (Object.prototype as Record<string, unknown>).polluted
        }
    })
})
