import type { RegexRequest } from './regexWorker'

let worker: Worker | null = null
let nextId = 0
const pending = new Map<number, (result: unknown, failed: boolean) => void>()
const timedOutPatterns = new Set<string>()

function resetWorker() {
    worker?.terminate()
    worker = null
    for (const done of pending.values()) done(undefined, true)
    pending.clear()
}

export function boundedRegex<T>(
    operation: RegexRequest['operation'],
    pattern: string,
    flags: string,
    input: string,
    replacement?: string,
    resultFormat?: string,
): Promise<T> {
    const key = JSON.stringify([pattern, flags])
    if (pattern.length > 4096 || input.length > 131072 || (replacement?.length ?? 0) > 16384 || (resultFormat?.length ?? 0) > 16384 ||
        timedOutPatterns.has(key) || pending.size >= 16 || typeof Worker === 'undefined') {
        return Promise.reject(new Error('Regex processing is unavailable or exceeds its limits'))
    }
    if (!worker) {
        worker = new Worker(new URL('./regexWorker.ts', import.meta.url), { type: 'module' })
        worker.onmessage = ({ data }) => {
            pending.get(data.id)?.(data.value, data.error === true)
            pending.delete(data.id)
        }
        worker.onerror = resetWorker
        worker.onmessageerror = resetWorker
    }
    const currentWorker = worker
    const id = nextId++
    return new Promise<T>((resolve, reject) => {
        const timer = setTimeout(() => {
            if (timedOutPatterns.size >= 128) timedOutPatterns.clear()
            timedOutPatterns.add(key)
            resetWorker()
        }, 500)
        pending.set(id, (value, failed) => {
            clearTimeout(timer)
            if (failed) reject(new Error('Regex processing failed or exceeded its deadline'))
            else resolve(value as T)
        })
        currentWorker.postMessage({ id, request: { pattern, flags, input, operation, replacement, resultFormat } })
    })
}
