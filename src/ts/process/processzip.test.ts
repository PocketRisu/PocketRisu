import { describe, expect, it, vi } from 'vitest'
import { Zip, ZipPassThrough, unzipSync, zipSync } from 'fflate'

vi.mock('../globalApi.svelte', () => {
    class AppendableBuffer {
        private parts: Uint8Array[] = []
        private size = 0
        append(data: Uint8Array) { this.parts.push(data); this.size += data.length }
        clear() { this.parts = []; this.size = 0 }
        length() { return this.size }
        get buffer() {
            const out = new Uint8Array(this.size)
            let offset = 0
            for (const part of this.parts) { out.set(part, offset); offset += part.length }
            return out
        }
    }
    class VirtualWriter {
        buf = new AppendableBuffer()
        write(data: Uint8Array) { this.buf.append(data) }
        close() {}
    }
    return {
        AppendableBuffer,
        VirtualWriter,
        saveAsset: vi.fn(async () => 'saved'),
    }
})
vi.mock('../util', () => ({ asBuffer: (data: Uint8Array) => data, Semaphore: class { async acquire() {} release() {} }, sleep: vi.fn() }))
vi.mock('../alert', () => ({ alertStore: { set: vi.fn() } }))
vi.mock('../parser/parser.svelte', () => ({ hasher: vi.fn() }))
vi.mock('../characterCards', () => ({ hubURL: '' }))

const { unzipImportArchive, CharXImporter, CharXWriter } = await import('./processzip')
const { VirtualWriter } = await import('../globalApi.svelte')

describe('bounded archive import', () => {
    it('reads a normal character package with a nested card', async () => {
        const zip = zipSync({
            'manifest.json': new TextEncoder().encode('{"type":"risuCharacterPackage"}'),
            'character/card.charx': new Uint8Array([1, 2, 3]),
        })
        const entries = await unzipImportArchive(zip)
        expect(new TextDecoder().decode(entries['manifest.json'])).toContain('risuCharacterPackage')
        expect([...entries['character/card.charx']]).toEqual([1, 2, 3])
    })

    it('imports a normal CharX card and its asset', async () => {
        const zip = zipSync({
            'card.json': new TextEncoder().encode('{"name":"Example"}'),
            'assets/icon.png': new Uint8Array([1, 2, 3]),
        })
        const importer = new CharXImporter()
        await importer.parse(zip)
        await importer.done()
        expect(JSON.parse(importer.cardData!)).toEqual({ name: 'Example' })
        expect(importer.assets['assets/icon.png']).toBe('saved')
    })

    it('allows other work to run while reading a larger normal archive', async () => {
        const zip = zipSync({ 'note.txt': new Uint8Array(300 * 1024) }, { level: 0 })
        let timerRan = false
        setTimeout(() => { timerRan = true }, 0)
        const entries = await unzipImportArchive(zip)
        expect(entries['note.txt'].length).toBe(300 * 1024)
        expect(timerRan).toBe(true)
    })

    it('honors cancellation before starting normal imports', async () => {
        const zip = zipSync({ 'card.json': new TextEncoder().encode('{}') })
        const signal = AbortSignal.abort()
        await expect(unzipImportArchive(zip, signal)).rejects.toMatchObject({ name: 'AbortError' })
        await expect(new CharXImporter().parse(zip, { signal })).rejects.toMatchObject({ name: 'AbortError' })
    })

    it('cancels a pending source read when the caller cancels', async () => {
        let cancelled = false
        const source = new ReadableStream<Uint8Array>({
            cancel() { cancelled = true },
        })
        const controller = new AbortController()
        const parsing = new CharXImporter().parse(source, { signal: controller.signal })
        controller.abort()
        await expect(parsing).rejects.toMatchObject({ name: 'AbortError' })
        expect(cancelled).toBe(true)
    })

    it('rejects path traversal, high-ratio zip bombs, and excessive entry counts', async () => {
        const traversal = zipSync({ '../escape.txt': new Uint8Array([1]) })
        await expect(unzipImportArchive(traversal)).rejects.toThrow('invalid entries')
        await expect(new CharXImporter().parse(traversal)).rejects.toThrow('invalid entries')

        const bomb = zipSync({ 'bomb.bin': new Uint8Array(2 * 1024 * 1024) }, { level: 9 })
        await expect(unzipImportArchive(bomb)).rejects.toThrow('size limit')
        await expect(new CharXImporter().parse(bomb)).rejects.toThrow('size limit')

        const many: Record<string, Uint8Array> = {}
        for (let i = 0; i < 1025; i++) many[`f${i}.txt`] = new Uint8Array(0)
        await expect(unzipImportArchive(zipSync(many, { level: 0 }))).rejects.toThrow('too many')
    })

    it('uses null-prototype maps and rejects prototype-pollution entry names', async () => {
        const importer = new CharXImporter()
        expect(Object.getPrototypeOf(importer.assets)).toBeNull()

        const chunks: Uint8Array[] = []
        const zip = new Zip((err, data) => { if (!err && data) chunks.push(data) })
        const entry = new ZipPassThrough('__proto__')
        zip.add(entry)
        entry.push(new Uint8Array([1, 2, 3]), true)
        zip.end()
        const protoZip = new Uint8Array(chunks.reduce((acc, c) => acc + c.length, 0))
        let off = 0
        for (const c of chunks) { protoZip.set(c, off); off += c.length }
        await expect(importer.parse(protoZip)).rejects.toThrow('invalid entries')

        const nestedZip = zipSync({ 'assets/constructor/a.png': new Uint8Array([1, 2, 3]) })
        await expect(new CharXImporter().parse(nestedZip)).rejects.toThrow('invalid entries')
    })
})

describe('CharXWriter filename sanitization', () => {
    it('preserves extensionless filenames and dotted directory paths instead of erasing them to empty string', async () => {
        const vw = new VirtualWriter()
        const writer = new CharXWriter(vw as any)
        await writer.init()
        await writer.write('assets/other/portrait', new TextEncoder().encode('img1'))
        await writer.write('assets/other/portrait', new TextEncoder().encode('img2'))
        await writer.write('README', new TextEncoder().encode('hello'))
        await writer.write('v1.0/notes', new TextEncoder().encode('notes1'))
        await writer.write('v1.0/notes', new TextEncoder().encode('notes2'))
        await writer.write('card.json', new TextEncoder().encode('{}'))
        await writer.end()

        const entries = unzipSync(vw.buf.buffer)
        expect(Object.keys(entries).sort()).toEqual([
            'README',
            'assets/other/portrait',
            'assets/other/portrait_1',
            'card.json',
            'v1.0/notes',
            'v1.0/notes_1',
        ])
        expect(new TextDecoder().decode(entries['assets/other/portrait'])).toBe('img1')
        expect(new TextDecoder().decode(entries['assets/other/portrait_1'])).toBe('img2')
        expect(new TextDecoder().decode(entries['README'])).toBe('hello')
    })
})
