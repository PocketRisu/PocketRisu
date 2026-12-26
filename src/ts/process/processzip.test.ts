import { describe, it, expect, vi, beforeEach } from 'vitest'
import * as fflate from 'fflate'

const MAX_ASSET_SIZE_BYTES = 50 * 1024 * 1024
const CHUNK_BYTES = 1024 * 1024

const saveAsset = vi.fn(async (data: Uint8Array) => `saved:${data.byteLength}`)
const hasher = vi.fn(async (data: Uint8Array) => `hash:${data.byteLength}`)

let appendableBufferAllocations = 0
let maxAppendedLength = 0

class TrackedAppendableBuffer {
    #buffer: Uint8Array
    #byteLength: number = 0

    constructor() {
        appendableBufferAllocations += 1
        this.#buffer = new Uint8Array(128)
    }

    get buffer(): Uint8Array {
        return this.#buffer.slice(0, this.#byteLength)
    }

    append(data: Uint8Array) {
        const requiredLength = this.#byteLength + data.length
        if (requiredLength > maxAppendedLength) {
            maxAppendedLength = requiredLength
        }
        if (this.#buffer.byteLength < requiredLength) {
            let newLength = this.#buffer.byteLength * 2
            while (newLength < requiredLength) {
                newLength *= 2
            }
            const newBuffer = new Uint8Array(newLength)
            newBuffer.set(this.#buffer)
            this.#buffer = newBuffer
        }
        this.#buffer.set(data, this.#byteLength)
        this.#byteLength += data.length
    }

    clear() {
        this.#buffer = new Uint8Array(128)
        this.#byteLength = 0
    }
}

vi.mock('../globalApi.svelte', () => ({
    AppendableBuffer: TrackedAppendableBuffer,
    saveAsset: (data: Uint8Array) => saveAsset(data),
}))
vi.mock('../alert', () => ({
    alertStore: { set: vi.fn() },
}))
vi.mock('../parser/parser.svelte', () => ({
    hasher: (data: Uint8Array) => hasher(data),
}))
vi.mock('../characterCards', () => ({
    hubURL: 'https://example.invalid',
}))
vi.mock('../util', async () => {
    class Semaphore {
        private available: number
        private readonly max: number
        private waiting: Array<() => void> = []

        constructor(max: number) {
            this.available = max
            this.max = max
        }

        async acquire(): Promise<void> {
            if (this.available > 0) {
                this.available -= 1
                return
            }
            await new Promise<void>(resolve => this.waiting.push(resolve))
        }

        release(): void {
            const next = this.waiting.shift()
            if (next) {
                next()
                return
            }
            if (this.available < this.max) {
                this.available += 1
            }
        }
    }

    return {
        Semaphore,
        asBuffer: (data: Uint8Array) => data,
        sleep: async () => {},
    }
})

const { CharXImporter } = await import('./processzip')

function buildStreamedZip(entries: Array<{ name: string; totalBytes: number; chunkBytes?: number; level?: 0 | 1 | 6 }>): Uint8Array {
    const out: Uint8Array[] = []
    let totalLen = 0
    const zip = new fflate.Zip((err, chunk) => {
        if (err) throw err
        out.push(chunk)
        totalLen += chunk.byteLength
    })

    for (const entry of entries) {
        const file = new fflate.ZipDeflate(entry.name, { level: entry.level ?? 1 })
        zip.add(file)
        const chunkSize = entry.chunkBytes ?? CHUNK_BYTES
        const reusable = new Uint8Array(Math.min(chunkSize, Math.max(entry.totalBytes, 1)))
        let remaining = entry.totalBytes
        while (remaining > 0) {
            const n = Math.min(remaining, reusable.byteLength)
            remaining -= n
            file.push(n === reusable.byteLength ? reusable : reusable.subarray(0, n), remaining === 0)
        }
        if (entry.totalBytes === 0) {
            file.push(new Uint8Array(0), true)
        }
    }

    zip.end()
    const merged = new Uint8Array(totalLen)
    let offset = 0
    for (const chunk of out) {
        merged.set(chunk, offset)
        offset += chunk.byteLength
    }
    return merged
}

function buildZipWithKnownHeaderSize(name: string, totalBytes: number, headerOriginalSize?: number): Uint8Array {
    const data = new Uint8Array(totalBytes)
    const zipBytes = fflate.zipSync({ [name]: data }, { level: 1 })
    if (headerOriginalSize !== undefined) {
        // Patch the local file header uncompressed size (offset 22, uint32 LE)
        // so fflate reports the spoofed/understated file.originalSize.
        const view = new DataView(zipBytes.buffer, zipBytes.byteOffset, zipBytes.byteLength)
        expect(view.getUint32(0, true)).toBe(0x04034b50)
        view.setUint32(22, headerOriginalSize, true)
    }
    return zipBytes
}

function observeOnFile(importer: InstanceType<typeof CharXImporter>) {
    const seen: Array<{ name: string; originalSize: number | undefined; terminated: boolean }> = []
    const origOnFile = importer.unzip.onfile
    importer.unzip.onfile = (file) => {
        const record = { name: file.name, originalSize: file.originalSize, terminated: false }
        seen.push(record)
        const origTerminate = file.terminate.bind(file)
        file.terminate = () => {
            record.terminated = true
            origTerminate()
        }
        origOnFile(file)
    }
    return seen
}

describe('CharXImporter 50 MiB asset size limit', () => {
    beforeEach(() => {
        saveAsset.mockClear()
        hasher.mockClear()
        appendableBufferAllocations = 0
        maxAppendedLength = 0
    })

    it('imports an asset of 50 MiB minus 1 byte', async () => {
        const size = MAX_ASSET_SIZE_BYTES - 1
        const zip = buildZipWithKnownHeaderSize('assets/just-under.bin', size)
        const importer = new CharXImporter()
        const seen = observeOnFile(importer)

        await importer.parse(zip)
        await importer.done()

        expect(seen).toEqual([expect.objectContaining({ name: 'assets/just-under.bin', originalSize: size })])
        expect(importer.assets).toEqual({ 'assets/just-under.bin': `saved:${size}` })
        expect(importer.excludedFiles).toEqual([])
        expect(importer.assetBuffers).toEqual({})
        expect(saveAsset).toHaveBeenCalledTimes(1)
    })

    it('imports an asset of exactly 50 MiB (inclusive limit)', async () => {
        const size = MAX_ASSET_SIZE_BYTES
        const zip = buildZipWithKnownHeaderSize('assets/exact-limit.bin', size)
        const importer = new CharXImporter()
        const seen = observeOnFile(importer)

        await importer.parse(zip)
        await importer.done()

        expect(seen).toEqual([expect.objectContaining({ name: 'assets/exact-limit.bin', originalSize: size })])
        expect(importer.assets).toEqual({ 'assets/exact-limit.bin': `saved:${size}` })
        expect(importer.excludedFiles).toEqual([])
        expect(importer.assetBuffers).toEqual({})
        expect(saveAsset).toHaveBeenCalledTimes(1)
    })

    it('excludes an asset of 50 MiB plus 1 byte before allocating a buffer', async () => {
        const size = MAX_ASSET_SIZE_BYTES + 1
        const zip = buildZipWithKnownHeaderSize('assets/too-large.bin', size)
        const importer = new CharXImporter()
        const seen = observeOnFile(importer)

        await importer.parse(zip)
        await importer.done()

        expect(seen).toEqual([expect.objectContaining({ name: 'assets/too-large.bin', originalSize: size })])
        expect(importer.assets).toEqual({})
        expect(importer.excludedFiles).toEqual(['assets/too-large.bin'])
        expect(importer.assetBuffers).toEqual({})
        expect(appendableBufferAllocations).toBe(0)
        expect(saveAsset).not.toHaveBeenCalled()
    })

    it('aborts a streaming entry with unknown size once it exceeds 50 MiB and leaves no buffer', async () => {
        const size = MAX_ASSET_SIZE_BYTES + CHUNK_BYTES
        const zip = buildStreamedZip([
            { name: 'assets/streamed-over.bin', totalBytes: size },
            { name: 'assets/ok.bin', totalBytes: 128 },
        ])
        const importer = new CharXImporter()
        const seen = observeOnFile(importer)

        await importer.parse(zip)
        await importer.done()

        expect(seen[0]).toEqual({ name: 'assets/streamed-over.bin', originalSize: undefined, terminated: true })
        expect(importer.excludedFiles).toEqual(['assets/streamed-over.bin'])
        expect(importer.assets).toEqual({ 'assets/ok.bin': 'saved:128' })
        expect(importer.assetBuffers).toEqual({})
        expect(maxAppendedLength).toBeLessThanOrEqual(MAX_ASSET_SIZE_BYTES)
        expect(saveAsset).toHaveBeenCalledTimes(1)
    })

    it('aborts an entry with an understated header size once decompressed bytes exceed 50 MiB', async () => {
        const size = MAX_ASSET_SIZE_BYTES + 1
        const zip = buildZipWithKnownHeaderSize('assets/understated.bin', size, 16)
        const importer = new CharXImporter()
        const seen = observeOnFile(importer)

        await importer.parse(zip)
        await importer.done()

        expect(seen).toEqual([{ name: 'assets/understated.bin', originalSize: 16, terminated: true }])
        expect(importer.excludedFiles).toEqual(['assets/understated.bin'])
        expect(importer.assets).toEqual({})
        expect(importer.assetBuffers).toEqual({})
        expect(maxAppendedLength).toBeLessThanOrEqual(MAX_ASSET_SIZE_BYTES)
        expect(saveAsset).not.toHaveBeenCalled()
    })
})

describe('CharXImporter upload flow', () => {
    beforeEach(() => { saveAsset.mockClear() })

    it('pauses reading above the queue budget and signals completion after the save', async () => {
        const size = 33 * CHUNK_BYTES
        const zip = buildZipWithKnownHeaderSize('assets/large.bin', size)
        const importer = new CharXImporter()
        importer.hashSignal = 'complete'
        let release!: (name: string) => void
        saveAsset.mockImplementationOnce(() => new Promise<string>(resolve => { release = resolve }))
        let parsed = false
        const parsing = importer.parse(zip).then(() => { parsed = true })
        await vi.waitFor(() => expect(saveAsset).toHaveBeenCalledTimes(1))
        expect(parsed).toBe(false)
        release('assets/large.bin')
        await parsing
        await importer.done()
        expect(saveAsset).toHaveBeenCalledTimes(2)
        expect(new TextDecoder().decode(saveAsset.mock.calls[1][0])).toBe('complete')
    })

    it('reports upload failure without marking an incomplete archive as saved', async () => {
        saveAsset.mockRejectedValueOnce(new Error('upload failed'))
        const importer = new CharXImporter()
        importer.hashSignal = 'incomplete'
        await importer.parse(buildZipWithKnownHeaderSize('assets/a.png', 24))
        await expect(importer.done()).rejects.toThrow('upload failed')
        expect(saveAsset).toHaveBeenCalledTimes(1)
    })
})
