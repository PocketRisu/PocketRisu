import { describe, expect, test, vi } from 'vitest'
import crc32 from 'crc/crc32'

vi.mock('./globalApi.svelte', () => {
    class AppendableBuffer {
        buffer: Uint8Array = new Uint8Array(0)
        deapended = 0
        append(data: Uint8Array) {
            const next = new Uint8Array(this.buffer.length + data.length)
            next.set(this.buffer, 0)
            next.set(data, this.buffer.length)
            this.buffer = next
        }
        deappend(length: number) {
            this.buffer = this.buffer.slice(length)
            this.deapended += length
        }
        slice(start: number, end: number) {
            return this.buffer.slice(start - this.deapended, end - this.deapended)
        }
        length() {
            return this.buffer.length + this.deapended
        }
    }
    class VirtualWriter {
        buf = new AppendableBuffer()
        write(data: Uint8Array) { this.buf.append(data) }
        close() {}
    }
    return { AppendableBuffer, VirtualWriter }
})
vi.mock('./util', () => ({
    blobToUint8Array: async (b: Blob) => new Uint8Array(await b.arrayBuffer()),
}))

const { PngChunk } = await import('./pngChunk')
const { VirtualWriter } = await import('./globalApi.svelte')

const PNG_SIG = new Uint8Array([137, 80, 78, 71, 13, 10, 26, 10])

function makeChunk(type: string, data: Uint8Array): Uint8Array {
    const typeBytes = new TextEncoder().encode(type)
    const out = new Uint8Array(12 + data.length)
    const dv = new DataView(out.buffer)
    dv.setUint32(0, data.length, false)
    out.set(typeBytes, 4)
    out.set(data, 8)
    const crc = crc32(Buffer.concat([typeBytes, data]))
    dv.setUint32(8 + data.length, crc >>> 0, false)
    return out
}

function makeTextChunk(key: string, value: string): Uint8Array {
    const keyBytes = new TextEncoder().encode(key)
    const valBytes = new TextEncoder().encode(value)
    const payload = new Uint8Array(keyBytes.length + 1 + valBytes.length)
    payload.set(keyBytes, 0)
    payload[keyBytes.length] = 0
    payload.set(valBytes, keyBytes.length + 1)
    return makeChunk('tEXt', payload)
}

function buildTestPng(extraChunks: Uint8Array[] = []): Uint8Array {
    // Valid 1x1 IHDR payload (13 bytes)
    const ihdr = new Uint8Array([0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0])
    const parts = [
        PNG_SIG,
        makeChunk('IHDR', ihdr),
        ...extraChunks,
        makeChunk('IEND', new Uint8Array(0)),
    ]
    const total = parts.reduce((acc, p) => acc + p.length, 0)
    const out = new Uint8Array(total)
    let off = 0
    for (const p of parts) {
        out.set(p, off)
        off += p.length
    }
    return out
}

function parseAllChunkTypes(png: Uint8Array): string[] {
    expect(png.slice(0, 8)).toEqual(PNG_SIG)
    const types: string[] = []
    let pos = 8
    while (pos < png.length) {
        const dv = new DataView(png.buffer, png.byteOffset + pos, 8)
        const len = dv.getUint32(0, false)
        const type = new TextDecoder().decode(png.slice(pos + 4, pos + 8))
        types.push(type)
        pos += 12 + len
    }
    expect(pos).toBe(png.length)
    return types
}

describe('PngChunk', () => {
    test('StreamChunkWriter preserves non-card tEXt chunks (e.g. Software / parameters) without corrupting the PNG', async () => {
        const inputPng = buildTestPng([
            makeTextChunk('Software', 'Stable Diffusion WebUI'),
            makeTextChunk('chara', 'old-card-payload'),
            makeTextChunk('Comment', 'portrait metadata'),
        ])

        const vwriter = new VirtualWriter()
        const streamWriter = new PngChunk.streamWriter(inputPng, vwriter as any)
        await streamWriter.init()
        await streamWriter.write('ccv3', 'new-v3-payload')
        await streamWriter.end()

        const outputPng = vwriter.buf.buffer
        // Output must be a structurally valid PNG with passing CRCs on every chunk
        expect(parseAllChunkTypes(outputPng)).toEqual(['IHDR', 'tEXt', 'tEXt', 'tEXt', 'IEND'])
        const chunks = PngChunk.read(outputPng, ['Software', 'Comment', 'chara', 'ccv3'], { checkCrc: true })
        expect(chunks).toEqual({
            Software: 'Stable Diffusion WebUI',
            Comment: 'portrait metadata',
            ccv3: 'new-v3-payload',
        })
    })

    test('PngChunk.trim preserves the 8-byte PNG signature and emits a single IEND chunk', () => {
        const inputPng = buildTestPng([
            makeTextChunk('chara', 'secret'),
            makeTextChunk('Software', 'GIMP'),
        ])

        const trimmed = new Uint8Array(PngChunk.trim(inputPng))
        expect(parseAllChunkTypes(trimmed)).toEqual(['IHDR', 'IEND'])
        expect(PngChunk.read(trimmed, ['chara', 'Software'], { checkCrc: true })).toEqual({})
    })
})
