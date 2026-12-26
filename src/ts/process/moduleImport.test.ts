import { beforeEach, describe, expect, it, vi } from 'vitest'
import { importModule, readModule } from './modules'

const mocks = vi.hoisted(() => ({
    save: vi.fn(), loadManifest: vi.fn(), select: vi.fn(), sleep: vi.fn(), error: vi.fn(),
    modules: [] as unknown[],
}))
vi.mock('../globalApi.svelte', () => ({ saveAsset: mocks.save, loadAssetManifestItems: mocks.loadManifest }))
vi.mock('../storage/database.svelte', () => ({ getDatabase: () => ({ modules: mocks.modules }) }))
vi.mock('../alert', () => ({
    alertWait: vi.fn(), alertClear: vi.fn(), alertError: mocks.error, alertConfirm: async () => false, notifySuccess: vi.fn(),
}))
vi.mock('src/lang', () => ({ language: { errors: { noData: 'no data' } } }))
vi.mock('../rpack/rpack_js', () => ({ decodeRPack: async (data: Uint8Array) => data }))
vi.mock('../util', () => ({ selectFileByDom: mocks.select, sleep: mocks.sleep }))
vi.mock('../characterCards', () => ({}))
vi.mock('./lorebook.svelte', () => ({}))
vi.mock('../media', () => ({}))
vi.mock('../stores.svelte', () => ({}))
vi.mock('../interchangeability', () => ({}))

function size(n: number) {
    const data = Buffer.alloc(4)
    data.writeUInt32LE(n)
    return data
}

function archive(assets: Uint8Array[], extra: Record<string, unknown> = {}) {
    const metadata = Buffer.from(JSON.stringify({
        type: 'risuModule',
        module: {
            name: 'file', id: 'old', lowLevelAccess: true, mcp: { url: 'old' },
            assets: assets.map((_, i) => ['asset' + i, '', 'png']),
            ...extra,
        },
    }))
    return Buffer.concat([
        Buffer.from([111, 0]), size(metadata.length), metadata,
        ...assets.flatMap(asset => [Buffer.from([1]), size(asset.length), asset]),
        Buffer.from([0]),
    ])
}

describe('streamed module import', () => {
    beforeEach(() => {
        vi.clearAllMocks()
        mocks.modules.length = 0
        mocks.save.mockImplementation(async (data: Uint8Array) => 'asset-' + data[0])
    })

    it('reads only file slices, re-reads the failed range and keeps asset order', async () => {
        const large = new Uint8Array(4 * 1024 * 1024).fill(7)
        const bytes = archive([large, new Uint8Array([3, 5])])
        const file = new File([new Uint8Array(bytes)], 'multi.risum')
        const read = vi.spyOn(file, 'arrayBuffer').mockRejectedValue(new Error('whole file read'))
        const slice = vi.spyOn(file, 'slice')
        mocks.select.mockResolvedValueOnce([file])
        mocks.save.mockRejectedValueOnce(new Error('offline'))
        await importModule()
        expect(read).not.toHaveBeenCalled()
        expect(slice.mock.calls.length).toBeGreaterThanOrEqual(3)
        expect(slice.mock.calls.at(-1)?.slice(0, 2)).toEqual([bytes.length - 8 - large.length, bytes.length - 8])
        expect(mocks.sleep).toHaveBeenCalledTimes(1)
        expect(mocks.modules).toEqual([expect.objectContaining({
            lowLevelAccess: false,
            assets: [['asset0', 'asset-7', 'png'], ['asset1', 'asset-3', 'png']],
        })])
        expect(mocks.modules[0]).not.toHaveProperty('mcp')
    })

    it('reads a view without consuming adjacent bytes and detaches the manifest', async () => {
        const data = archive([], { assets: undefined, assetManifest: { id: 'original' } })
        const view = Buffer.concat([Buffer.from([1, 2]), data, Buffer.from([3])]).subarray(2, data.length + 2)
        mocks.loadManifest.mockResolvedValueOnce([['logo', 'assets/foo.png', 'png']])
        const result = await readModule(view)
        expect(result.id).not.toBe('old')
        expect(result.assetManifest).toBeUndefined()
        expect(result.assets).toEqual([['logo', 'assets/foo.png', 'png']])
    })

    it('rejects truncated lengths, missing payloads and a missing end marker', async () => {
        const data = archive([new Uint8Array([7, 8])])
        for (const offset of [4, data.length - 5, data.length - 2, data.length - 1]) {
            await expect(readModule(new Blob([new Uint8Array(data.subarray(0, offset))]))).rejects.toThrow(RangeError)
        }
    })

    it('waits for outstanding uploads on invalid input and never inserts a broken module', async () => {
        const data = archive([new Uint8Array([1])])
        data[data.length - 1] = 9
        const file = new File([new Uint8Array(data)], 'bad.risum')
        mocks.select.mockResolvedValueOnce([file])
        let finish!: (value: string) => void
        mocks.save.mockImplementationOnce(() => new Promise<string>(resolve => { finish = resolve }))
        const importing = importModule()
        await vi.waitFor(() => expect(mocks.save).toHaveBeenCalledOnce())
        expect(mocks.error).not.toHaveBeenCalled()
        finish('saved')
        await importing
        expect(mocks.error).toHaveBeenCalledOnce()
        expect(mocks.modules).toEqual([])
    })
})
