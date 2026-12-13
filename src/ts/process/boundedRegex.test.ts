import { afterEach, expect, test, vi } from 'vitest'

afterEach(() => {
    vi.useRealTimers()
    vi.unstubAllGlobals()
    vi.resetModules()
})

test('terminates an unavailable worker and lets other patterns proceed', async () => {
    vi.useFakeTimers()
    const terminate = vi.fn()
    let worker: {
        onmessage?: (message: { data: { id: number, value: boolean } }) => void
        posted?: { id: number }
    }
    vi.stubGlobal('Worker', class {
        posted?: { id: number }
        terminate = terminate
        constructor() { worker = this }
        postMessage(message: { id: number }) { this.posted = message }
    })
    const { boundedRegex } = await import('./boundedRegex')
    const waiting = expect(boundedRegex('test', 'one', '', 'one')).rejects.toThrow('deadline')
    await vi.advanceTimersByTimeAsync(500)
    await waiting
    expect(terminate).toHaveBeenCalledTimes(1)

    const next = boundedRegex('test', 'two', '', 'two')
    worker.onmessage({ data: { id: worker.posted.id, value: true } })
    await expect(next).resolves.toBe(true)
})
