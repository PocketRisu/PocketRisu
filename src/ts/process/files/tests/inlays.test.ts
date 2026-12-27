import fc from 'fast-check'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import type { InlayAsset } from '../inlays'
import {
    createInlayFromData,
    getInlayAsset,
    getInlayAssetForPlugin,
    getInlayAssetBlob,
    getCharacterChatIndex,
    listInlayAssets,
    listInlayExplorerItems,
    postInlayAsset,
    reencodeImage,
    removeInlayAsset,
    scanLocalInlayReferences,
    setInlayAsset,
    writeInlayImage,
    __resetInlayStorageForTest,
} from '../inlays'

//#region module mocks

// happy-dom canvas getContext returns null
const fakeCtx = {
    drawImage: vi.fn(),
}
const origCreateElement = document.createElement.bind(document)
vi.spyOn(document, 'createElement').mockImplementation((tag: string, options?: any) => {
    const el = origCreateElement(tag, options)
    if (tag === 'canvas') {
        ;(el as HTMLCanvasElement).getContext = (() => fakeCtx) as any
        ;(el as HTMLCanvasElement).toBlob = ((cb: BlobCallback, type?: string) => {
            cb(new Blob(['fake-image'], { type: type || 'image/png' }))
        }) as any
    }
    return el
})

const { nodeStorageMap, inlayMetaMap } = vi.hoisted(() => ({
    nodeStorageMap: new Map<string, Uint8Array>(),
    inlayMetaMap: new Map<string, any>(),
}))

vi.mock('src/ts/storage/nodeStorage', () => {
    class MockNodeStorage {
        authChecked = true
        async setItem(key: string, value: Uint8Array) {
            nodeStorageMap.set(key, value)
        }
        async getItem(key: string) {
            return nodeStorageMap.get(key) ?? null
        }
        async removeItem(key: string) {
            nodeStorageMap.delete(key)
        }
        async keys(prefix = '') {
            const ks = [...nodeStorageMap.keys()]
            return prefix ? ks.filter(k => k.startsWith(prefix)) : ks
        }
        async getItems(keys: string[]) {
            return keys
                .filter((key) => nodeStorageMap.has(key))
                .map((key) => ({ key, value: Buffer.from(nodeStorageMap.get(key)!) }))
        }
        async setItems(entries: {key: string, value: Uint8Array}[]) {
            for (const entry of entries) {
                nodeStorageMap.set(entry.key, entry.value)
            }
        }
        listItem = this.keys
    }
    return { NodeStorage: MockNodeStorage }
})

vi.mock('src/ts/process/files/inlayMeta', () => ({
    getInlayMeta: vi.fn(async (id: string) => inlayMetaMap.get(id) ?? null),
    getInlayMetasBatch: vi.fn(async (ids: string[]) => Object.fromEntries(
        ids
            .filter((id) => inlayMetaMap.has(id))
            .map((id) => [id, inlayMetaMap.get(id)])
    )),
    setInlayMeta: vi.fn(async (id: string, meta: any) => { inlayMetaMap.set(id, meta) }),
    removeInlayMeta: vi.fn(async (id: string) => { inlayMetaMap.delete(id) }),
    buildInlayMeta: vi.fn((existing: any) => ({
        createdAt: existing?.createdAt ?? Date.now(),
        updatedAt: Date.now(),
    })),
    listInlayMetaEntries: vi.fn(async () => [...inlayMetaMap.entries()]),
}))

vi.mock('uuid', () => ({
    v4: vi.fn(() => 'test-uuid-1234'),
}))

const { getDatabaseMock } = vi.hoisted(() => ({
    getDatabaseMock: vi.fn<() => any>(() => ({ characters: [] })),
}))

vi.mock(import('src/ts/storage/database.svelte'), () => ({
    getDatabase: getDatabaseMock,
    getCurrentCharacter: vi.fn(() => null),
    getCurrentChat: vi.fn(() => null),
}))

vi.mock(
    import('src/ts/util'),
    () =>
        ({
            asBuffer: (arr: Uint8Array) => arr,
            // modules.ts (pulled in via the stores $effect) imports this from util
            checkPersonaBinded: () => null,
        }) as typeof import('src/ts/util'),
)

//#endregion

const supportedAudioExts = ['wav', 'mp3', 'ogg', 'flac'] as const
const supportedVideoExts = ['webm', 'mp4', 'mkv'] as const
const supportedImageExts = ['jpg', 'jpeg', 'png', 'gif', 'webp', 'avif'] as const
const allSupportedExts = [...supportedAudioExts, ...supportedVideoExts, ...supportedImageExts]

function makeImage(w: number, h: number): HTMLImageElement {
    const img = new Image()
    Object.defineProperty(img, 'width', { get: () => w })
    Object.defineProperty(img, 'height', { get: () => h })
    Object.defineProperty(img, 'onload', {
        set(fn: () => void) {
            fn?.()
        },
        get() {
            return null
        },
    })
    return img
}

beforeEach(() => {
    vi.clearAllMocks()
    nodeStorageMap.clear()
    inlayMetaMap.clear()
    getDatabaseMock.mockReturnValue({ characters: [] })
    __resetInlayStorageForTest()
})

test('plugin reads expose the original time without inventing dates for older inlays', async () => {
    const asset: InlayAsset = { data: '{}', ext: 'json', type: 'signature', name: 'signature' }
    await setInlayAsset('stamp', asset)
    const created = inlayMetaMap.get('stamp').createdAt
    expect(created).toBeGreaterThan(0)
    expect(await getInlayAssetForPlugin('stamp')).toMatchObject({ ...asset, created })
    inlayMetaMap.delete('stamp')
    expect(await getInlayAssetForPlugin('stamp')).not.toHaveProperty('created')
    expect(await getInlayAssetForPlugin('missing')).toBeNull()
})

describe('setInlayAsset', () => {
    test('stores an asset in the storage', async () => {
        const asset: InlayAsset = {
            data: new Blob(['hello'], { type: 'text/plain' }),
            ext: 'png',
            height: 100,
            width: 100,
            name: 'test.png',
            type: 'image',
        }

        await setInlayAsset('asset-1', asset)

        const stored = await getInlayAsset('asset-1')
        expect(stored).toMatchObject({ ext: 'png', name: 'test.png', type: 'image', height: 100, width: 100 })
        expect(typeof stored!.data).toBe('string')
    })

    test('overwrites an existing asset with the same id', async () => {
        const first: InlayAsset = {
            data: new Blob(['a']),
            ext: 'png',
            height: 10,
            name: 'first.png',
            type: 'image',
            width: 10,
        }
        const second: InlayAsset = {
            data: new Blob(['b']),
            ext: 'png',
            height: 20,
            name: 'second.png',
            type: 'image',
            width: 20,
        }

        await setInlayAsset('id-1', first)
        await setInlayAsset('id-1', second)

        const stored = await getInlayAsset('id-1')
        expect(stored).toMatchObject({
            height: 20,
            name: 'second.png',
            type: 'image',
            width: 20,
        })
    })
})

describe('getInlayAsset', () => {
    test('returns null for a non-existent id', async () => {
        const result = await getInlayAsset('does-not-exist')
        expect(result).toBeNull()
    })

    test('returns asset with base64 data URI when stored as Blob', async () => {
        const blob = new Blob(['test-data'], { type: 'text/plain' })
        const asset: InlayAsset = {
            data: blob,
            ext: 'png',
            height: 50,
            width: 50,
            name: 'blob-asset.png',
            type: 'image',
        }
        await setInlayAsset('blob-id', asset)

        const result = await getInlayAsset('blob-id')

        expect(result!.data).toMatch(/^data:/)
        expect(result!.name).toBe('blob-asset.png')
    })

    test('returns asset with string data as-is when stored as string', async () => {
        const b64 = 'data:image/png;base64,aGVsbG8='
        const asset: InlayAsset = {
            data: b64,
            ext: 'png',
            height: 50,
            width: 50,
            name: 'string-asset.png',
            type: 'image',
        }
        await setInlayAsset('str-id', asset)

        const result = await getInlayAsset('str-id')
        expect(result!.data).toBe(b64)
    })
})

describe('getInlayAssetBlob', () => {
    test('returns null for a non-existent id', async () => {
        const result = await getInlayAssetBlob('does-not-exist')
        expect(result).toBeNull()
    })

    test('returns Blob data when stored as Blob', async () => {
        const blob = new Blob(['binary-data'], { type: 'image/png' })
        const asset: InlayAsset = {
            data: blob,
            ext: 'png',
            height: 64,
            width: 64,
            name: 'blob.png',
            type: 'image',
        }
        await setInlayAsset('blob-id', asset)

        const result = await getInlayAssetBlob('blob-id')
        expect(result!.data).toBeInstanceOf(Blob)
    })

    test('migrates string data to Blob', async () => {
        const b64 = 'data:image/png;base64,aGVsbG8='
        const asset: InlayAsset = {
            data: b64,
            ext: 'png',
            height: 32,
            width: 32,
            name: 'legacy.png',
            type: 'image',
        }
        await setInlayAsset('legacy-id', asset)

        const result = await getInlayAssetBlob('legacy-id')
        expect(result!.data).toBeInstanceOf(Blob)

        // After migration, subsequent blob fetch also returns Blob
        const result2 = await getInlayAssetBlob('legacy-id')
        expect(result2!.data).toBeInstanceOf(Blob)
    })
})

describe('listInlayAssets', () => {
    test('returns empty array when no assets exist', async () => {
        const result = await listInlayAssets()
        expect(result).toEqual([])
    })

    test('returns all stored assets as [id, asset] tuples', async () => {
        const asset1: InlayAsset = {
            data: new Blob(['a']),
            ext: 'png',
            height: 10,
            width: 10,
            name: 'a.png',
            type: 'image',
        }
        const asset2: InlayAsset = {
            data: new Blob(['b']),
            ext: 'mp3',
            height: 0,
            width: 0,
            name: 'b.mp3',
            type: 'audio',
        }
        await setInlayAsset('id-a', asset1)
        await setInlayAsset('id-b', asset2)

        const result = await listInlayAssets()
        expect(result).toMatchObject([
            ['id-a', { name: 'a.png' }],
            ['id-b', { name: 'b.mp3' }],
        ])
    })
})

describe('getCharacterChatIndex', () => {
    test('returns lightweight character/chat index with valid ids only', () => {
        getDatabaseMock.mockReturnValue({
            characters: [
                {
                    chaId: 'char-1',
                    chats: [
                        { id: 'chat-1', name: 'First Chat' },
                        { id: 'chat-2', name: '' },
                        { name: 'Missing Id Chat' },
                    ],
                    name: 'Alice',
                },
                {
                    chaId: 'char-2',
                    chats: [{ id: 'chat-3', name: 'Third Chat' }],
                    name: '',
                },
                {
                    chats: [{ id: 'chat-4', name: 'Should Skip' }],
                    name: 'No Id',
                },
            ],
        })

        expect(getCharacterChatIndex()).toEqual([
            {
                chaId: 'char-1',
                chats: [
                    { id: 'chat-1', name: 'First Chat' },
                    { id: 'chat-2', name: 'chat-2' },
                ],
                name: 'Alice',
            },
            {
                chaId: 'char-2',
                chats: [{ id: 'chat-3', name: 'Third Chat' }],
                name: 'char-2',
            },
        ])
    })
})

describe('listInlayExplorerItems', () => {
    test('returns lightweight explorer items without loading full asset body', async () => {
        inlayMetaMap.set('img-1', {
            charId: 'char-1',
            chatId: 'chat-1',
            createdAt: 10,
            updatedAt: 20,
        })

        await setInlayAsset('img-1', {
            data: new Blob(['img-data'], { type: 'image/png' }),
            ext: 'png',
            height: 128,
            name: 'thumb-image.png',
            type: 'image',
            width: 256,
        })

        const infoOnlyValue = new TextEncoder().encode(JSON.stringify({
            ext: 'mp3',
            name: 'audio-file.mp3',
            type: 'audio',
        }))
        nodeStorageMap.set('inlay/audio-1', new TextEncoder().encode(JSON.stringify({
            data: 'data:audio/mp3;base64,YQ==',
            ext: 'mp3',
            name: 'audio-file.mp3',
            type: 'audio',
        })))
        nodeStorageMap.set('inlay_info/audio-1', infoOnlyValue)

        const result = await listInlayExplorerItems()
        const byId = Object.fromEntries(result.map((item) => [item.id, item]))

        expect(byId['img-1']).toMatchObject({
            ext: 'png',
            hasMeta: true,
            name: 'thumb-image.png',
            type: 'image',
        })

        expect(byId['audio-1']).toMatchObject({
            ext: 'mp3',
            hasMeta: false,
            name: 'audio-file.mp3',
            type: 'audio',
        })
    })
})

describe('removeInlayAsset', () => {
    test('does not throw when removing a non-existent id', async () => {
        await expect(removeInlayAsset('nope')).resolves.not.toThrow()
    })
})

describe('postInlayAsset', () => {
    test('stores audio asset and returns id', async () => {
        const data = new Uint8Array([0xff, 0xfb, 0x90, 0x00])
        const result = await postInlayAsset({
            name: 'clip.mp3',
            data,
        })
        expect(result).toBe('test-uuid-1234')

        const stored = await getInlayAssetBlob('test-uuid-1234')
        expect(stored).toMatchObject({
            data: expect.any(Blob),
            ext: 'mp3',
            name: 'clip.mp3',
            type: 'audio',
        })
    })

    test('stores video asset and returns id', async () => {
        const data = new Uint8Array([0x1a, 0x45, 0xdf, 0xa3])
        const result = await postInlayAsset({
            name: 'video.webm',
            data,
        })
        expect(result).toBe('test-uuid-1234')

        const stored = await getInlayAssetBlob('test-uuid-1234')
        expect(stored).toMatchObject({
            data: expect.any(Blob),
            ext: 'webm',
            name: 'video.webm',
            type: 'video',
        })
    })

    test('returns null for any unsupported extension', async () => {
        await fc.assert(
            fc.asyncProperty(
                fc.string({ minLength: 1, maxLength: 10 }).filter((ext) => !allSupportedExts.includes(ext.toLowerCase() as any)),
                async (ext) => {
                    nodeStorageMap.clear()
                    inlayMetaMap.clear()
                    __resetInlayStorageForTest()
                    const result = await postInlayAsset({
                        name: `file.${ext}`,
                        data: new Uint8Array([0x00]),
                    })
                    expect(result).toBeNull()
                },
            ),
        )
    })

    test('routes audio extensions to audio type', async () => {
        await fc.assert(
            fc.asyncProperty(fc.constantFrom(...supportedAudioExts), async (ext) => {
                nodeStorageMap.clear()
                inlayMetaMap.clear()
                __resetInlayStorageForTest()
                const result = await postInlayAsset({
                    name: `sound.${ext}`,
                    data: new Uint8Array([0x00]),
                })
                expect(result).not.toBeNull()
                const stored = await getInlayAssetBlob(result!)
                expect(stored!.type).toBe('audio')
                expect(stored!.ext).toBe(ext)
            }),
        )
    })

    test('routes video extensions to video type', async () => {
        await fc.assert(
            fc.asyncProperty(fc.constantFrom(...supportedVideoExts), async (ext) => {
                nodeStorageMap.clear()
                inlayMetaMap.clear()
                __resetInlayStorageForTest()
                const result = await postInlayAsset({
                    name: `clip.${ext}`,
                    data: new Uint8Array([0x00]),
                })
                expect(result).not.toBeNull()
                const stored = await getInlayAssetBlob(result!)
                expect(stored!.type).toBe('video')
                expect(stored!.ext).toBe(ext)
            }),
        )
    })
})

describe('writeInlayImage', () => {
    test('stores image asset with correct metadata and returns id', async () => {
        const imgObj = makeImage(200, 100)

        const result = await writeInlayImage(imgObj, {
            name: 'photo.jpg',
            ext: 'jpg',
            id: 'custom-id',
        })

        expect(result).toBe('custom-id')

        const stored = await getInlayAssetBlob('custom-id')
        expect(stored).toMatchObject({
            data: expect.any(Blob),
            ext: 'webp',
            height: 100,
            name: 'photo.jpg',
            type: 'image',
            width: 200,
        })
    })

    test('stores image as lossless PNG when inlayImageLossless is true', async () => {
        getDatabaseMock.mockReturnValue({ characters: [], inlayImageLossless: true })
        const imgObj = makeImage(200, 100)

        const result = await writeInlayImage(imgObj, {
            name: 'photo.jpg',
            ext: 'jpg',
            id: 'lossless-id',
        })

        expect(result).toBe('lossless-id')

        const stored = await getInlayAssetBlob('lossless-id')
        expect(stored).toMatchObject({
            data: expect.any(Blob),
            ext: 'png',
            height: 100,
            name: 'photo.jpg',
            type: 'image',
            width: 200,
        })
    })

    test('generates uuid when no id is provided', async () => {
        const imgObj = makeImage(50, 50)

        const result = await writeInlayImage(imgObj)
        expect(result).toBe('test-uuid-1234')

        const stored = await getInlayAssetBlob('test-uuid-1234')
        expect(stored!.name).toBe('test-uuid-1234')
    })

    test('output pixels never exceed 1024 * 1024', async () => {
        await fc.assert(
            fc.asyncProperty(fc.integer({ min: 1, max: 10000 }), fc.integer({ min: 1, max: 10000 }), async (w, h) => {
                nodeStorageMap.clear()
                inlayMetaMap.clear()
                __resetInlayStorageForTest()
                const img = makeImage(w, h)
                await writeInlayImage(img, { id: 'prop-img' })
                const stored = await getInlayAssetBlob('prop-img')

                expect(stored!.width! * stored!.height!).toBeLessThanOrEqual(1024 * 1024)
                expect(stored!.width!).toBeGreaterThan(0)
                expect(stored!.height!).toBeGreaterThan(0)
            }),
        )
    })

    test('preserves aspect ratio when downscaling', async () => {
        await fc.assert(
            fc.asyncProperty(
                fc.integer({ min: 1025, max: 10000 }),
                fc.integer({ min: 1025, max: 10000 }),
                async (w, h) => {
                    nodeStorageMap.clear()
                    inlayMetaMap.clear()
                    __resetInlayStorageForTest()
                    const img = makeImage(w, h)
                    await writeInlayImage(img, { id: 'ratio-img' })
                    const stored = await getInlayAssetBlob('ratio-img')

                    const originalRatio = w / h
                    const storedRatio = stored!.width! / stored!.height!
                    expect(Math.abs(originalRatio - storedRatio) / originalRatio).toBeLessThan(0.01)
                },
            ),
        )
    })

    test('does not resize images within pixel budget', async () => {
        await fc.assert(
            fc.asyncProperty(fc.integer({ min: 1, max: 1024 }), fc.integer({ min: 1, max: 1024 }), async (w, h) => {
                nodeStorageMap.clear()
                inlayMetaMap.clear()
                __resetInlayStorageForTest()
                const img = makeImage(w, h)
                await writeInlayImage(img, { id: 'small-img' })

                const stored = await getInlayAssetBlob('small-img')
                expect(stored).toMatchObject({
                    height: h,
                    width: w,
                })
            }),
        )
    })
})

describe('createInlayFromData', () => {
    // happy-dom does not load images, so onload/onerror never fire naturally
    class FakeImage {
        onload: (() => void) | null = null
        onerror: (() => void) | null = null
        width = 200
        height = 100
        #src = ''
        get src() {
            return this.#src
        }
        set src(value: string) {
            this.#src = value
            queueMicrotask(() => {
                if (value.includes('bad-image')) this.onerror?.()
                else this.onload?.()
            })
        }
    }

    const origCreateObjectURL = URL.createObjectURL
    const origRevokeObjectURL = URL.revokeObjectURL

    beforeEach(() => {
        vi.stubGlobal('Image', FakeImage)
        URL.createObjectURL = vi.fn(() => 'blob:fake-url')
        URL.revokeObjectURL = vi.fn()
    })

    afterEach(() => {
        vi.unstubAllGlobals()
        URL.createObjectURL = origCreateObjectURL
        URL.revokeObjectURL = origRevokeObjectURL
    })

    test('a broken attachment rejects and releases its URL instead of waiting forever', async () => {
        vi.mocked(URL.createObjectURL).mockReturnValue('blob:bad-image')
        await expect(postInlayAsset({ name: 'broken.png', data: new Uint8Array([1]) })).rejects.toThrow(/Failed to decode/)
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:bad-image')
        expect(nodeStorageMap.size).toBe(0)
    }, 1000)

    test('an attachment keeps its filename and releases its URL after encoding', async () => {
        const id = await postInlayAsset({ name: 'photo.webp', data: new Uint8Array([1]) })
        expect(await getInlayAssetBlob(id!)).toMatchObject({ name: 'photo.webp', type: 'image' })
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:fake-url')
    })

    test('failed export image conversion also releases the blob', async () => {
        vi.stubGlobal('Image', class { async decode() { throw new Error('bad bytes') } })
        await expect(reencodeImage(new Uint8Array([1]))).rejects.toThrow('bad bytes')
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:fake-url')
    })

    test('creates an image inlay from a data URI string', async () => {
        const result = await createInlayFromData('data:image/png;base64,aGVsbG8=')

        expect(result).toBe('test-uuid-1234')
        const stored = await getInlayAssetBlob('test-uuid-1234')
        expect(stored).toMatchObject({
            data: expect.any(Blob),
            // PocketRisu stores inlay images as WebP unless inlayImageLossless is on
            ext: 'webp',
            name: 'test-uuid-1234',
            type: 'image',
        })
    })

    test('creates an image inlay from raw bytes and revokes the object URL', async () => {
        const pngSignature = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
        const result = await createInlayFromData(pngSignature, 'gen.png')

        expect(result).toBe('test-uuid-1234')
        expect(URL.createObjectURL).toHaveBeenCalledOnce()
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:fake-url')
        const stored = await getInlayAssetBlob('test-uuid-1234')
        expect(stored).toMatchObject({
            name: 'gen.png',
            type: 'image',
        })
    })

    test('rejects and revokes the object URL when raw bytes cannot be decoded', async () => {
        vi.mocked(URL.createObjectURL).mockReturnValue('blob:bad-image')

        await expect(createInlayFromData(new Uint8Array([0x00, 0x01]))).rejects.toThrow(
            /Failed to decode/,
        )
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:bad-image')
        expect(nodeStorageMap.size).toBe(0)
    })

    test('rejects instead of hanging when the image cannot be decoded', async () => {
        await expect(createInlayFromData('data:bad-image')).rejects.toThrow(/Failed to decode/)
        expect(nodeStorageMap.size).toBe(0)
    })

    test('rejects strings that are not data URIs', async () => {
        await expect(createInlayFromData('https://example.com/x.png')).rejects.toThrow(
            /must be an image data URI/,
        )
        expect(nodeStorageMap.size).toBe(0)
    })

    test('rejects and revokes the object URL when drawing the image throws', async () => {
        fakeCtx.drawImage.mockImplementationOnce(() => {
            throw new Error('draw failed')
        })

        await expect(createInlayFromData(new Uint8Array([0x89, 0x50, 0x4e, 0x47]))).rejects.toThrow(
            /draw failed/,
        )
        expect(URL.revokeObjectURL).toHaveBeenCalledWith('blob:fake-url')
        expect(nodeStorageMap.size).toBe(0)
    })

    test('rejects when the canvas has no 2D context', async () => {
        vi.mocked(document.createElement).mockImplementationOnce((tag: string, options?: any) => {
            const el = origCreateElement(tag, options)
            if (tag === 'canvas') {
                ;(el as HTMLCanvasElement).getContext = (() => null) as any
            }
            return el
        })

        await expect(createInlayFromData('data:image/png;base64,aGVsbG8=')).rejects.toThrow(
            /2D context/,
        )
        expect(nodeStorageMap.size).toBe(0)
    })
})

// These properties run 100 samples with two asynchronous FileReader conversions
// each. Allow slower Windows timers without reducing the sample coverage.
const blobPropertyTestTimeout = 15_000

describe('set -> get round-trip', () => {
    test('preserves metadata through setInlayAsset -> getInlayAsset', async () => {
        await fc.assert(
            fc.asyncProperty(
                fc.string({ minLength: 1, maxLength: 20 }),
                fc.string({ minLength: 1, maxLength: 30 }),
                fc.string({ minLength: 1, maxLength: 5 }),
                fc.nat({ max: 5000 }),
                fc.nat({ max: 5000 }),
                async (id, name, ext, width, height) => {
                    nodeStorageMap.clear()
                    inlayMetaMap.clear()
                    __resetInlayStorageForTest()
                    const blob = new Blob(['data'], { type: 'application/octet-stream' })
                    const asset: InlayAsset = {
                        data: blob,
                        ext,
                        height,
                        width,
                        name,
                        type: 'image',
                    }

                    await setInlayAsset(id, asset)

                    const result = await getInlayAsset(id)
                    expect(result).toMatchObject({
                        data: expect.any(String),
                        ext,
                        height,
                        width,
                        name,
                        type: 'image',
                    })
                },
            ),
        )
    }, blobPropertyTestTimeout)
})

describe('set -> remove -> get', () => {
    test('asset is always null after removal', async () => {
        await fc.assert(
            fc.asyncProperty(fc.string({ minLength: 1, maxLength: 20 }), async (id) => {
                nodeStorageMap.clear()
                inlayMetaMap.clear()
                __resetInlayStorageForTest()
                const asset: InlayAsset = {
                    data: new Blob(['x']),
                    ext: 'png',
                    height: 1,
                    width: 1,
                    name: 'tmp.png',
                    type: 'image',
                }

                await setInlayAsset(id, asset)
                expect(await getInlayAsset(id)).not.toBeNull()

                await removeInlayAsset(id)
                expect(await getInlayAsset(id)).toBeNull()
            }),
        )
    }, blobPropertyTestTimeout)
})

describe('scanLocalInlayReferences', () => {
    test('counts the other swipes and script variables of a chat', () => {
        getDatabaseMock.mockReturnValue({
            characters: [{
                chats: [{
                    scriptstate: { $img: '{{inlay::from-var}}', $count: 3 },
                    message: [{
                        role: 'char',
                        data: 'shown {{inlay::shown}}',
                        swipes: ['older {{inlayed::from-swipe}}', 'shown {{inlay::shown}}'],
                        swipeId: 1,
                    }],
                }],
            }],
        })
        const { refCounts, totalMessages } = scanLocalInlayReferences()
        for (const id of ['shown', 'from-swipe', 'from-var']) expect(refCounts[id]).toBeGreaterThan(0)
        expect(totalMessages).toBe(1)
    })
})
