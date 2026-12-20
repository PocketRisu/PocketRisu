import { beforeEach, describe, expect, test, vi } from 'vitest'

const globalFetch = vi.fn()
let dbRef: any
const writePersistentJson = vi.fn(async (..._args: any[]) => {})
const readPersistentJson = vi.fn(async (..._args: any[]) => null)
const readPersistentJsonMany = vi.fn(async (..._args: any[]) => new Map())

vi.mock('src/ts/globalApi.svelte', () => ({ globalFetch: (...a: any[]) => globalFetch(...a) }))
vi.mock('src/ts/storage/database.svelte', () => ({ getDatabase: () => dbRef }))
vi.mock('../util', () => ({ appendLastPath: (url: string, part: string) => `${url}/${part}` }))
vi.mock('src/ts/util', () => ({ appendLastPath: (url: string, part: string) => `${url}/${part}` }))
vi.mock('../stores.svelte', () => ({
    hypaV3ProgressStore: { set: () => {} },
    selectedCharID: { set: () => {}, subscribe: () => () => {} },
    DBState: { db: {} },
    ReloadChatPointer: { set: () => {}, update: () => {} },
    ReloadGUIPointer: { set: () => {}, update: () => {} },
    CurrentTriggerIdStore: { set: () => {}, subscribe: () => () => {} },
}))
vi.mock('./command', () => ({ processMultiCommand: async () => {} }))
vi.mock('./triggers', () => ({ runTrigger: async () => null }))
vi.mock('../request/request', () => ({ requestChatData: async () => ({ type: 'fail', result: '' }) }))
vi.mock('../request/modelPresetBinding', () => ({ resolveChatMaxResponseTokens: () => 0, resolveClassicModelId: (v: any) => v }))
vi.mock('../webllm', () => ({ chatCompletion: async () => '', unloadEngine: async () => {} }))
vi.mock('../index.svelte', () => ({ sendChat: async () => {} }))
vi.mock('../storage/persistentKv', () => ({
    makeHashedStorageKey: async (prefix: string, raw: string) => `${prefix}${raw}`,
    readPersistentJson: (...a: any[]) => readPersistentJson(...a),
    readPersistentJsonMany: (...a: any[]) => readPersistentJsonMany(...a),
    writePersistentJson: (...a: any[]) => writePersistentJson(...a),
}))
vi.mock('src/ts/storage/persistentKv', () => ({
    makeHashedStorageKey: async (prefix: string, raw: string) => `${prefix}${raw}`,
    readPersistentJson: (...a: any[]) => readPersistentJson(...a),
    readPersistentJsonMany: (...a: any[]) => readPersistentJsonMany(...a),
    writePersistentJson: (...a: any[]) => writePersistentJson(...a),
}))
vi.mock('../parser/parser.svelte', () => ({ hasher: async () => 'h' }))
vi.mock('../transformers', () => ({ runEmbedding: async () => [] }))

const { HypaProcesser } = await import('./hypamemory')

const EMB: Record<string, number[]> = {
    x: [1, 0],
    y: [0, 5],
    z: [3, 4],
    q: [1, 1],
    hi: [9, 9],
}

beforeEach(() => {
    globalFetch.mockReset()
    globalFetch.mockImplementation(async (_url: string, opts: any) => {
        const input = opts.body.input
        const texts = Array.isArray(input) ? input : [input]
        return { ok: true, data: { data: texts.map((t: string) => ({ embedding: EMB[t] ?? [0.5, 0.5] })) } }
    })
    writePersistentJson.mockClear()
    readPersistentJson.mockClear()
    readPersistentJsonMany.mockClear()
    dbRef = { hypaModel: 'MiniLM', hypaCustomSettings: {} }
})

describe('HypaProcesser.similaritySearch ordering', () => {
    test('ranks results by descending similarity', async () => {
        const p = new HypaProcesser('custom', 'http://local/embed')
        await p.addText(['x', 'y', 'z'])
        // dot products with query [1,1]: x=1, y=5, z=7
        const result = await p.similaritySearch('q')
        expect(result).toEqual(['z', 'y', 'x'])
    })
})

describe('HypaProcesser.testText cache key', () => {
    test('is model-aware: switching the custom model re-embeds', async () => {
        dbRef.hypaCustomSettings = { model: 'm1' }
        const p1 = new HypaProcesser('custom', 'http://local/embed')
        await p1.testText('hi')
        expect(globalFetch).toHaveBeenCalledTimes(1)

        dbRef.hypaCustomSettings = { model: 'm2' }
        const p2 = new HypaProcesser('custom', 'http://local/embed')
        const vec = await p2.testText('hi')
        expect(globalFetch).toHaveBeenCalledTimes(2)
        expect(vec).toEqual([9, 9])
        const lastWrite = writePersistentJson.mock.calls.at(-1)
        expect(lastWrite[0]).toBe('cache/hypa-vector/hi|custom-m2')
    })
})