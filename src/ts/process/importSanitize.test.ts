import { describe, expect, test, vi } from 'vitest'
import * as fflate from 'fflate'
import {
    boundedDecompress,
    isSafeRemoteBlockName,
    readBoundedStream,
    safeJsonParse,
    stripDangerousKeys,
} from './importSanitize'

vi.mock('../globalApi.svelte', () => ({
    AppendableBuffer: class {
        private parts: Uint8Array[] = []
        private size = 0
        append(data: Uint8Array) { this.parts.push(data); this.size += data.length }
        length() { return this.size }
        get buffer() {
            const out = new Uint8Array(this.size)
            let offset = 0
            for (const part of this.parts) { out.set(part, offset); offset += part.length }
            return out
        }
    },
    saveAsset: vi.fn(async () => 'saved'),
    downloadFile: vi.fn(),
    readImage: vi.fn(),
    loadAssetManifestItems: vi.fn(),
}))
vi.mock('../util', () => ({
    blobToUint8Array: vi.fn(),
    selectSingleFile: vi.fn(),
    sleep: vi.fn(),
}))
vi.mock('../alert', () => ({
    alertError: vi.fn(),
    alertConfirm: vi.fn(async () => false),
    alertWait: vi.fn(),
    alertClear: vi.fn(),
    notifySuccess: vi.fn(),
    alertStore: { set: vi.fn() },
}))
vi.mock('../stores.svelte', () => ({
    DBState: { db: { modules: [], characters: [] } },
    selectedCharID: { subscribe: () => () => {} },
    selIdState: { selId: -1 },
    moduleBackgroundEmbedding: { set: vi.fn() },
    ReloadGUIPointer: { set: vi.fn() },
}))
vi.mock('../parser/parser.svelte', () => ({
    hasher: vi.fn(),
    risuChatParser: vi.fn((s: string) => s),
}))
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => ({ modules: [], characters: [] }),
    getCurrentCharacter: () => null,
    getCurrentChat: () => null,
}))
vi.mock('../characterCards', () => ({
    importCharacterProcess: vi.fn(),
}))

const { PngChunk } = await import('../pngChunk')
const { readModule } = await import('./modules')

describe('importSanitize & decoder bounds', () => {
    test('safeJsonParse and stripDangerousKeys strip prototype-pollution keys recursively', () => {
        const parsed = safeJsonParse('{"__proto__":{"polluted":true},"constructor":{"x":1},"prototype":{"y":2},"nested":{"__proto__":{"z":3},"ok":42}}')
        expect(({} as any).polluted).toBeUndefined()
        expect(Object.prototype.hasOwnProperty.call(parsed, '__proto__')).toBe(false)
        expect(Object.prototype.hasOwnProperty.call(parsed, 'constructor')).toBe(false)
        expect(Object.prototype.hasOwnProperty.call(parsed, 'prototype')).toBe(false)
        expect(Object.prototype.hasOwnProperty.call(parsed.nested, '__proto__')).toBe(false)
        expect(parsed.nested.ok).toBe(42)

        const obj: Record<string, unknown> = Object.defineProperty({ keep: 1 }, '__proto__', {
            value: { hacked: true },
            enumerable: true,
            configurable: true,
            writable: true,
        })
        Object.defineProperty(obj, 'constructor', {
            value: 'bad',
            enumerable: true,
            configurable: true,
            writable: true,
        })
        obj.prototype = 'bad'
        stripDangerousKeys(obj)
        expect(Object.prototype.hasOwnProperty.call(obj, '__proto__')).toBe(false)
        expect(Object.prototype.hasOwnProperty.call(obj, 'constructor')).toBe(false)
        expect(Object.prototype.hasOwnProperty.call(obj, 'prototype')).toBe(false)
        expect(obj.keep).toBe(1)
    })

    test('boundedDecompress and readBoundedStream reject decompression bombs', async () => {
        const payload = new Uint8Array(64 * 1024).fill(65)
        const compressed = fflate.gzipSync(payload)
        expect(boundedDecompress(compressed, 64 * 1024).byteLength).toBe(64 * 1024)
        expect(() => boundedDecompress(compressed, 1024)).toThrow(/size limit/)

        const stream = new ReadableStream<Uint8Array>({
            start(controller) {
                controller.enqueue(new Uint8Array(2048))
                controller.enqueue(new Uint8Array(2048))
                controller.close()
            },
        })
        await expect(readBoundedStream(stream, 3000)).rejects.toThrow(/size limit/)
    })

    test('isSafeRemoteBlockName rejects path traversal and separators', () => {
        expect(isSafeRemoteBlockName('char_1234-abcd')).toBe(true)
        expect(isSafeRemoteBlockName('../secret')).toBe(false)
        expect(isSafeRemoteBlockName('a/b')).toBe(false)
        expect(isSafeRemoteBlockName('a\\b')).toBe(false)
        expect(isSafeRemoteBlockName('bad\0name')).toBe(false)
        expect(isSafeRemoteBlockName('')).toBe(false)
    })

    test('PngChunk rejects oversized or truncated chunk lengths', async () => {
        const sig = new Uint8Array([137, 80, 78, 71, 13, 10, 26, 10])
        // Chunk claiming 200 MiB length (> 64 MiB limit)
        const fakeLen = new Uint8Array([0x0c, 0x80, 0x00, 0x00])
        const fakeType = new TextEncoder().encode('tEXt')
        const fakeCrc = new Uint8Array(4)
        const crafted = new Uint8Array([...sig, ...fakeLen, ...fakeType, ...fakeCrc])

        expect(() => PngChunk.read(crafted, ['chara'])).toThrow(/oversized|Invalid/)
        const gen = PngChunk.readGenerator(crafted)
        await expect(gen.next()).rejects.toThrow(/oversized|Invalid/)
    })

    test('readModule rejects truncated buffers and oversized mainLen', async () => {
        // Magic 111, version 0, mainLen = 40 MiB (> 32 MiB limit)
        const badHeader = Buffer.alloc(6)
        badHeader.writeUInt8(111, 0)
        badHeader.writeUInt8(0, 1)
        badHeader.writeUInt32LE(40 * 1024 * 1024, 2)
        await expect(readModule(badHeader)).rejects.toThrow(/exceeds size|bounds/)

        const truncated = Buffer.from([111, 0, 10, 0])
        await expect(readModule(truncated)).rejects.toThrow(/Truncated/)
    })
})
