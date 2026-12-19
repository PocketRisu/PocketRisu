import { beforeEach, describe, expect, test, vi } from 'vitest'

vi.mock('../alert', () => ({
    alertInput: vi.fn(),
    waitAlert: vi.fn(),
    notifyError: vi.fn(),
}))

vi.mock('./risuSave', () => ({
    decodeRisuSave: vi.fn(),
    encodeRisuSaveLegacy: vi.fn(),
}))

vi.mock('./database.svelte', () => ({
    normalizeChat: (chat: any) => chat,
}))

const { NodeStorage, StorageRequestError } = await import('./nodeStorage')

function jsonResponse(status: number, body: any = {}) {
    return new Response(JSON.stringify(body), {
        status,
        headers: { 'content-type': 'application/json' },
    })
}

function setUpStorage(fetchMock: ReturnType<typeof vi.fn>) {
    ;(NodeStorage as any).sessionInitialized = true
    ;(NodeStorage as any).sessionPending = null

    const delay = vi.fn(async () => {})
    const storage = new NodeStorage(fetchMock as any, {
        baseDelayMs: 0,
        delay,
        random: () => 1,
    })
    storage.authChecked = true
    vi.spyOn(storage, 'createAuth').mockResolvedValue('token')

    return { storage }
}

describe('NodeStorage bulk getItems & authenticatedFetch hardening', () => {
    beforeEach(() => {
        vi.restoreAllMocks()
    })

    test('chunks keys into 500-key batches and recursively splits on HTTP 413', async () => {
        const calls: string[][] = []
        const fetchMock = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
            const batch = JSON.parse(String(init?.body ?? '[]')) as string[]
            calls.push(batch)
            if (batch.length > 300) {
                return jsonResponse(413, { error: 'Payload too large' })
            }
            return jsonResponse(
                200,
                batch.map((key) => ({
                    key,
                    value: Buffer.from(`v:${key}`).toString('base64'),
                }))
            )
        })
        const { storage } = setUpStorage(fetchMock)

        const keys = Array.from({ length: 1050 }, (_, i) => `k/${i}`)
        const rows = await storage.getItems(keys)

        expect(rows).toHaveLength(1050)
        expect(rows[0].key).toBe('k/0')
        expect(rows[0].value.toString('utf-8')).toBe('v:k/0')
        expect(rows[1049].key).toBe('k/1049')
        // 500 (-> 413, split 250+250), 500 (-> 413, split 250+250), 50 (= 7 calls)
        expect(calls.map((c) => c.length)).toEqual([500, 250, 250, 500, 250, 250, 50])
    })

    test('throws StorageRequestError when bulk-read returns an error status', async () => {
        const fetchMock = vi.fn().mockResolvedValue(jsonResponse(500, { error: 'disk failure' }))
        const { storage } = setUpStorage(fetchMock)

        await expect(storage.getItems(['a'])).rejects.toBeInstanceOf(StorageRequestError)
    })

    test('authenticatedFetch retries once on Token Expired and dispatches risu-session-deactivated on 423', async () => {
        const fetchMock = vi
            .fn()
            .mockResolvedValueOnce(jsonResponse(401, { error: 'Token Expired' }))
            .mockResolvedValueOnce(jsonResponse(200, { ok: true }))
            .mockResolvedValueOnce(jsonResponse(423, { code: 'ACCOUNT_IMPORT_ACTIVE' }))
        const { storage } = setUpStorage(fetchMock)
        const checkAuthSpy = vi.spyOn(storage as any, 'checkAuth').mockResolvedValue(undefined)

        const first = await storage.authenticatedFetch('/api/db/wal-checkpoint', { method: 'POST' })
        expect(first.status).toBe(200)
        expect(checkAuthSpy).toHaveBeenCalledTimes(3)

        const events: any[] = []
        const listener = (ev: Event) => events.push((ev as CustomEvent).detail)
        window.addEventListener('risu-session-deactivated', listener)
        try {
            const locked = await storage.authenticatedFetch('/api/db/optimize', { method: 'POST' })
            expect(locked.status).toBe(423)
            expect(events).toEqual([{ code: 'ACCOUNT_IMPORT_ACTIVE' }])
        } finally {
            window.removeEventListener('risu-session-deactivated', listener)
        }
    })

    test('authenticatedFetch retries on Invalid Token error', async () => {
        const fetchMock = vi
            .fn()
            .mockResolvedValueOnce(jsonResponse(401, { error: 'Invalid Token' }))
            .mockResolvedValueOnce(jsonResponse(200, { ok: true }))
        const { storage } = setUpStorage(fetchMock)
        const checkAuthSpy = vi.spyOn(storage as any, 'checkAuth').mockResolvedValue(undefined)

        const res = await storage.authenticatedFetch('/api/db/wal-checkpoint', { method: 'POST' })
        expect(res.status).toBe(200)
        expect(fetchMock).toHaveBeenCalledTimes(2)
        expect(checkAuthSpy).toHaveBeenCalledTimes(3)
    })

    test('getPluginStorageAll cancels NDJSON reader and releases lock when callback throws', async () => {
        const encoder = new TextEncoder()
        let cancelled = false
        const body = new ReadableStream<Uint8Array>({
            pull(controller) {
                controller.enqueue(encoder.encode('["k1","v1"]\n["k2","v2"]\n'))
            },
            cancel() {
                cancelled = true
            },
        })
        const fetchMock = vi.fn().mockResolvedValue(new Response(body, { status: 200 }))
        const { storage } = setUpStorage(fetchMock)
        vi.spyOn(storage as any, 'checkAuth').mockResolvedValue(undefined)

        await expect(
            storage.getPluginStorageAll(() => {
                throw new Error('entry failed')
            })
        ).rejects.toThrow('entry failed')

        expect(cancelled).toBe(true)
        expect(body.locked).toBe(false)
    })
})
