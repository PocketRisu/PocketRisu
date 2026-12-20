import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const TRACKED_GLOBALS = [
    'ReadableStream',
    'WritableStream',
    'TransformStream',
    'Buffer',
    'safeStructuredClone',
    'polyfilledDragDrop',
] as const

type TrackedGlobal = (typeof TRACKED_GLOBALS)[number]

function setGlobal(key: TrackedGlobal, value: unknown) {
    Object.defineProperty(globalThis, key, {
        value,
        writable: true,
        configurable: true,
        enumerable: true,
    })
}

describe('polyfill (web-streams-polyfill v4)', () => {
    const savedDescriptors = new Map<TrackedGlobal, PropertyDescriptor | undefined>()

    beforeEach(() => {
        savedDescriptors.clear()
        for (const key of TRACKED_GLOBALS) {
            savedDescriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key))
        }
    })

    afterEach(() => {
        for (const key of TRACKED_GLOBALS) {
            const desc = savedDescriptors.get(key)
            if (desc) {
                Object.defineProperty(globalThis, key, desc)
            } else {
                Reflect.deleteProperty(globalThis, key)
            }
        }
        vi.resetModules()
    })

    it('installs web-streams-polyfill constructors when global streams are missing and pipes chunks end-to-end', async () => {
        setGlobal('ReadableStream', undefined)
        setGlobal('WritableStream', undefined)
        setGlobal('TransformStream', undefined)

        vi.resetModules()
        await import('./polyfill')
        const wsp = await import('web-streams-polyfill')

        expect(globalThis.ReadableStream).toBe(wsp.ReadableStream)
        expect(globalThis.WritableStream).toBe(wsp.WritableStream)
        expect(globalThis.TransformStream).toBe(wsp.TransformStream)

        const written: string[] = []
        const source = new globalThis.ReadableStream<string>({
            start(controller) {
                controller.enqueue('alpha')
                controller.enqueue('beta')
                controller.close()
            },
        })
        const upper = new globalThis.TransformStream<string, string>({
            transform(chunk, controller) {
                controller.enqueue(chunk.toUpperCase())
            },
        })
        const sink = new globalThis.WritableStream<string>({
            write(chunk) {
                written.push(chunk)
            },
        })

        await source.pipeThrough(upper).pipeTo(sink)
        expect(written).toEqual(['ALPHA', 'BETA'])
    })

    it('preserves existing global stream constructors when already defined', async () => {
        class CustomReadableStream {}
        class CustomWritableStream {}
        class CustomTransformStream {}

        setGlobal('ReadableStream', CustomReadableStream)
        setGlobal('WritableStream', CustomWritableStream)
        setGlobal('TransformStream', CustomTransformStream)

        vi.resetModules()
        await import('./polyfill')

        expect(globalThis.ReadableStream).toBe(CustomReadableStream)
        expect(globalThis.WritableStream).toBe(CustomWritableStream)
        expect(globalThis.TransformStream).toBe(CustomTransformStream)
    })
})
